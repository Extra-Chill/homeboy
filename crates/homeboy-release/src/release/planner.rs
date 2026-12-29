//! Release planning: validate inputs and build the executable release plan.

use crate::release::version;
use homeboy_core::engine::validation::ValidationCollector;
use homeboy_core::error::{Error, Result};

use super::context::{load_component, resolve_extensions};
use super::plan_steps::{
    build_preflight_steps, build_prepared_release_pr_resume_steps,
    build_release_steps_with_reconciliation,
};
use super::planning_changelog::{build_changelog_plan, changelog_entries_for_range};
use super::planning_policy::release_skip_plan;
use super::planning_semver::{
    authoritative_descendant_release_tag, build_semver_recommendation, current_version_tag_at_head,
    current_version_tag_name, release_version_baseline, validate_current_version_tag_reachable,
    validate_release_version_floor,
};
use super::planning_worktree::validate_release_worktree;
use super::scope::ReleaseScope;
use super::types::{
    ReleaseBumpPolicy, ReleaseBumpPolicySignal, ReleaseChangelogPlan, ReleaseOptions, ReleasePlan,
    ReleaseSemverRecommendation,
};

pub(super) const OVERSIZED_PATCH_RELEASE_ITEM_THRESHOLD: usize = 50;

pub(super) fn oversized_patch_release_bump(bump: &str, item_count: usize) -> &str {
    if bump == "patch" && item_count >= OVERSIZED_PATCH_RELEASE_ITEM_THRESHOLD {
        "minor"
    } else {
        bump
    }
}

/// Plan a release: run all preflight validations, then return a description
/// of the steps the executor will run. Used by `--dry-run` to preview work
/// without side effects and by release execution to drive the same steps.
///
/// Requires a clean working tree (uncommitted changes cause an error).
pub(crate) fn plan(component_id: &str, options: &ReleaseOptions) -> Result<ReleasePlan> {
    plan_with_tags(component_id, options, options.cascade_preview)
}

/// [`plan`] for a caller that has just fetched tags to resolve the bump. The
/// plan reads the same local history, so both describe one commit range.
pub(super) fn plan_with_fetched_tags(
    component_id: &str,
    options: &ReleaseOptions,
) -> Result<ReleasePlan> {
    plan_with_tags(component_id, options, true)
}

fn plan_with_tags(
    component_id: &str,
    options: &ReleaseOptions,
    local_history: bool,
) -> Result<ReleasePlan> {
    let component = load_component(component_id, options)?;
    let extensions = resolve_extensions(&component)?;

    let mut v = ValidationCollector::new();
    let mut warnings = Vec::new();

    let mut release_scope = ReleaseScope::resolve(&component, component_id)?;
    if local_history {
        release_scope = release_scope.with_local_history();
    }
    let version_info = v.capture(version::read_component_version(&component), "version");
    if options.pipeline.protected_branch_resume {
        v.finish()?;
        let version = version_info
            .as_ref()
            .expect("validated release version is present")
            .version
            .clone();
        let mut steps = build_preflight_steps(options, None, &extensions);
        steps.extend(build_prepared_release_pr_resume_steps(
            &component,
            release_scope.tag_name(&version),
        ));
        return Ok(ReleasePlan::new(
            component_id,
            true,
            steps,
            None,
            Vec::new(),
            Vec::new(),
        ));
    }
    if !options.pipeline.head {
        if let Some(info) = version_info.as_ref().filter(|_| !options.cascade_preview) {
            if let Some(tag) = authoritative_descendant_release_tag(&release_scope, &info.version)?
            {
                return Ok(super::planning_policy::superseded_release_plan(
                    component_id,
                    &tag,
                ));
            }
        }
        // Preview cannot rely on the apply path's remote-sync fast-forward.
        // Refuse known-stale checkouts even if HEAD has unreleased commits.
        if options.dry_run {
            guard_stale_primary(component_id, &release_scope.git_root)?;
        }
        if let Some(info) = version_info.as_ref() {
            super::planning_changelog::guard_prepared_untagged_release(
                &component,
                component_id,
                &release_scope,
                &info.version,
            )?;
        }
    }
    if let Some(ref info) = version_info {
        if let Some(message) = v
            .capture(
                validate_current_version_tag_reachable(&release_scope, &info.version),
                "tag",
            )
            .flatten()
        {
            let tag_name = current_version_tag_name(&release_scope, &info.version);
            v.push(
                "tag",
                &message,
                Some(serde_json::json!({
                    "version": &info.version,
                    "tag": &tag_name,
                    "recovery": [
                        format!("Inspect the existing tag: git show --no-patch --decorate {}", tag_name),
                        format!("If the orphaned tag is abandoned, delete it locally and remotely: git tag -d {} && git push origin :refs/tags/{}", tag_name, tag_name),
                        format!("Then rerun recovery: homeboy release {} --recover", component_id),
                        format!("If the tag is valid, check out or merge the tagged release commit before releasing {}", component_id),
                    ]
                })),
            );
        }
    }
    let refresh = if component.release.refresh_dependencies && !options.pipeline.head {
        let refresh = super::dependency_refresh::preview(&component)?;
        for message in super::dependency_refresh::skip_messages(&refresh) {
            homeboy_core::log_status!("release", "{}", message);
            warnings.push(message);
        }
        Some(refresh)
    } else {
        None
    };
    let has_refresh = refresh.as_ref().is_some_and(|r| r.updated_count > 0);
    let mut effective_options = options.clone();
    if has_refresh {
        if effective_options.bump_type == "none" {
            effective_options.bump_type = "patch".to_string();
        }
        // Dependency updates are release evidence even when HEAD is a release tag.
        effective_options.bump_policy.force_empty_release = true;
    }
    let options = &effective_options;
    // The bump and the changelog describe one commit range, read once: a tag
    // published while planning cannot give them different ranges.
    let range = if options.pipeline.head {
        None
    } else {
        Some(super::planning_semver::resolve_tag_and_commits(
            &release_scope,
        )?)
    };
    let mut semver_recommendation = match &range {
        Some(range) => build_semver_recommendation(&component, &options.bump_type, range)?,
        None => None,
    };

    if has_refresh && semver_recommendation.is_none() {
        let latest_tag = range.as_ref().and_then(|(tag, _)| tag.clone());
        semver_recommendation = Some(ReleaseSemverRecommendation {
            latest_tag,
            range: "dependency-stack-refresh".to_string(),
            commits: Vec::new(),
            recommended_bump: Some("patch".to_string()),
            requested_bump: options.bump_type.clone(),
            is_underbump: false,
            reasons: vec!["Declared dependency updates are releasable changes".to_string()],
            non_conventional_commit_count: 0,
            considered_commit_count: 0,
            bump_policy: None,
        });
    }

    if !options.pipeline.head {
        // Catch "release vX.Y.Z already exists at HEAD" before the bump/semver
        // gate so a forced re-run after a prior partial release sees a clear
        // skip plan instead of a downstream changelog contract error for the
        // next version (issue #4316).
        let release_already_at_head = version_info.as_ref().and_then(|info| {
            current_version_tag_at_head(&release_scope, &info.version)
                .ok()
                .flatten()
        });

        // Preserve the original stale-at-tag check for apply. (#7945 / #7435)
        if !options.dry_run && release_already_at_head.is_some() {
            guard_stale_primary(component_id, &release_scope.git_root)?;
        }

        if let Some(mut skip_plan) = release_skip_plan(
            component_id,
            options,
            semver_recommendation.clone(),
            release_already_at_head
                .as_deref()
                .filter(|_| !has_refresh && !options.pending_cascade_pin),
        ) {
            skip_plan.plan.warnings.extend(warnings);
            return Ok(skip_plan);
        }
    }

    let mut pending_entries = range
        .and_then(|range| {
            v.capture(
                changelog_entries_for_range(&component, component_id, options, range),
                "commits",
            )
        })
        .unwrap_or_default();

    if let Some(refresh) = refresh.as_ref().filter(|_| has_refresh) {
        for edge in &refresh.edges {
            if edge.state == homeboy_core::deps::DependencyStackEdgeRefreshState::Updated {
                let (entry, warning) = super::dependency_refresh::changelog_entry(&component, edge);
                pending_entries
                    .entry("changed".to_string())
                    .or_default()
                    .push(entry);
                if let Some(warning) = warning {
                    homeboy_core::log_status!("release", "{}", warning);
                    warnings.push(warning);
                }
            }
        }
    }

    let version_baseline = if let Some(ref info) = version_info {
        if options.pipeline.head {
            None
        } else {
            v.capture(
                if options.pipeline.exact {
                    super::planning_semver::exact_release_baseline(&release_scope, &info.version)
                } else {
                    release_version_baseline(&release_scope, &info.version)
                },
                "tag",
            )
        }
    } else {
        None
    };
    let new_version = if let Some(ref info) = version_info {
        if options.pipeline.head {
            Some(info.version.clone())
        } else {
            let baseline = version_baseline.clone().unwrap_or_else(|| {
                super::planning_semver::ReleaseVersionBaseline {
                    source: info.version.clone(),
                    authoritative: info.version.clone(),
                    tag: None,
                }
            });
            if let Some(tag) = baseline.tag.as_deref() {
                warnings.push(format!(
                    "Reconciling source version targets from {} to reachable release tag {} before planning the next release from {}.",
                    info.version, tag, baseline.authoritative
                ));
            }
            match version::increment_version(&baseline.authoritative, &options.bump_type) {
                Some(ver) => Some(ver),
                None => {
                    v.push(
                        "version",
                        &format!("Invalid version format: {}", info.version),
                        None,
                    );
                    None
                }
            }
        }
    } else {
        None
    };

    if let (Some(ref info), Some(ref next_version)) = (&version_info, &new_version) {
        if let Some(message) = validate_release_version_floor(
            semver_recommendation
                .as_ref()
                .and_then(|rec| rec.latest_tag.as_deref()),
            version_baseline
                .as_ref()
                .map(|baseline| baseline.authoritative.as_str())
                .unwrap_or(&info.version),
            next_version,
        ) {
            v.push("version", &message, None);
        }
    }

    if let Some(ref info) = version_info {
        let release_notes_tag = options
            .pipeline
            .head
            .then(|| release_scope.tag_name(&info.version));
        if let Some(details) =
            validate_release_worktree(&component, options, info, release_notes_tag.as_deref())?
        {
            v.push(
                "working_tree",
                "Uncommitted changes detected",
                Some(details),
            );
        }
    }

    v.finish()?;

    let version_info = version_info.ok_or_else(|| {
        Error::internal_unexpected("version_info missing after validation".to_string())
    })?;
    let new_version = new_version.ok_or_else(|| {
        Error::internal_unexpected("new_version missing after validation".to_string())
    })?;

    let mut hints = Vec::new();
    let changelog_plan = build_changelog_plan(&component, options, pending_entries)?;
    if let Some(warning) = apply_oversized_patch_release_policy(
        &mut semver_recommendation,
        &changelog_plan,
        &options.bump_type,
        &version_info.version,
        options.bump_policy.force_lower_bump,
    ) {
        warnings.push(warning);
    }

    let mut steps = build_preflight_steps(options, semver_recommendation.as_ref(), &extensions);
    if let Some(refresh) = refresh.as_ref().filter(|_| has_refresh) {
        let mut step =
            homeboy_core::plan::PlanStep::ready("deps.stack.refresh", "deps.stack.refresh")
                .label("Refresh declared dependency stack")
                .build();
        step.needs = steps
            .iter()
            .filter(|step| step.status == homeboy_core::plan::PlanStepStatus::Ready)
            .map(|step| step.id.clone())
            .collect();
        step.inputs.insert(
            "preview".to_string(),
            serde_json::to_value(refresh).map_err(|e| Error::internal_unexpected(e.to_string()))?,
        );
        steps.push(step);
        // Refresh can change pins after the initial quality checks (including
        // version-file edges with no edge-local hooks). Always test that tree,
        // even for tag-only releases or when preflight checks were skipped.
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "post_refresh.test",
            "preflight.test",
            "Test refreshed dependency stack",
            vec!["deps.stack.refresh".to_string()],
            homeboy_core::plan::PlanValues::new(),
        ));
    }
    steps.extend(build_release_steps_with_reconciliation(
        &component,
        &extensions,
        version_baseline
            .as_ref()
            .filter(|baseline| baseline.tag.is_some())
            .map(|baseline| baseline.authoritative.as_str())
            .unwrap_or(&version_info.version),
        &new_version,
        &changelog_plan,
        options,
        &release_scope,
        &mut warnings,
        &mut hints,
        version_baseline.as_ref().and_then(|baseline| {
            (baseline.tag.is_some() && baseline.source != baseline.authoritative)
                .then_some(baseline.source.as_str())
        }),
    )?);

    if has_refresh {
        for step in steps.iter_mut().filter(|step| {
            matches!(
                step.kind.as_str(),
                "changelog.finalize" | "version.reconcile"
            )
        }) {
            step.needs.push("post_refresh.test".to_string());
        }
    }

    if options.dry_run {
        hints.push("Dry run: no changes will be made".to_string());
    }

    Ok(ReleasePlan::new(
        component_id,
        true,
        steps,
        semver_recommendation,
        warnings,
        hints,
    ))
}

/// Refuse to plan against a checkout known to be behind its upstream.
/// Use local tracking refs so the guard works offline and only fires when Git
/// already knows the checkout is behind (#10649, #7945, #7435).
fn guard_stale_primary(component_id: &str, git_root: &str) -> Result<()> {
    let Ok(snapshot) = homeboy_core::git::get_repo_snapshot(git_root) else {
        return Ok(());
    };

    let behind = snapshot.behind.unwrap_or(0);
    if behind == 0 {
        return Ok(());
    }

    Err(Error::invalid_argument(
        "release-stale-checkout",
        format!(
            "Refusing to plan a release for `{component_id}` from a stale checkout: branch `{branch}` is {behind} commit(s) behind its upstream. Refresh the checkout with `git pull --ff-only`, then rerun the release preview.",
            branch = snapshot.branch,
        ),
    ))
}

fn apply_oversized_patch_release_policy(
    semver_recommendation: &mut Option<ReleaseSemverRecommendation>,
    changelog_plan: &ReleaseChangelogPlan,
    requested_bump: &str,
    current_version: &str,
    force_lower_bump: bool,
) -> Option<String> {
    let semver_recommendation = semver_recommendation.as_mut()?;
    if !is_explicit_patch_bump(requested_bump, current_version) {
        return None;
    }
    if semver_recommendation.recommended_bump.as_deref() != Some("patch") {
        return None;
    }

    let releasable_commit_count = semver_recommendation
        .commits
        .iter()
        .filter(|commit| {
            matches!(
                commit.commit_type.as_str(),
                "breaking" | "feature" | "fix" | "other"
            )
        })
        .count();
    let changelog_entry_count = changelog_plan.entry_count;
    let signals = [
        ("releasable_commit_count", releasable_commit_count),
        ("changelog_entry_count", changelog_entry_count),
    ]
    .into_iter()
    .filter(|(_, observed)| *observed >= OVERSIZED_PATCH_RELEASE_ITEM_THRESHOLD)
    .map(|(name, observed)| ReleaseBumpPolicySignal {
        name: name.to_string(),
        observed,
        threshold: OVERSIZED_PATCH_RELEASE_ITEM_THRESHOLD,
    })
    .collect::<Vec<_>>();
    if signals.is_empty() {
        return None;
    }

    semver_recommendation.recommended_bump = Some("minor".to_string());
    semver_recommendation.is_underbump = true;
    semver_recommendation.bump_policy = Some(ReleaseBumpPolicy {
        policy: "oversized-explicit-patch-range".to_string(),
        signals,
        override_used: force_lower_bump,
    });
    semver_recommendation.reasons.push(format!(
        "release range has {} releasable commits and {} changelog entries; release-train-sized patch ranges require a minor bump",
        releasable_commit_count, changelog_entry_count
    ));

    Some(format!(
        "Patch release range is large ({} releasable commits, {} changelog entries). Consider `--bump minor` for release-train-sized changes, or confirm the patch scope before releasing.",
        releasable_commit_count, changelog_entry_count
    ))
}

fn is_explicit_patch_bump(requested_bump: &str, current_version: &str) -> bool {
    if requested_bump == "patch" {
        return true;
    }

    let Ok(current) = semver::Version::parse(current_version) else {
        return false;
    };
    let Ok(requested) = semver::Version::parse(requested_bump) else {
        return false;
    };

    requested.major == current.major
        && requested.minor == current.minor
        && requested.patch > current.patch
}

#[cfg(test)]
mod tests {
    use super::{
        apply_oversized_patch_release_policy, guard_stale_primary, oversized_patch_release_bump,
        plan,
    };
    use crate::release::types::{
        ReleaseChangelogPlan, ReleaseOptions, ReleasePipelineOptions, ReleaseSemverCommit,
        ReleaseSemverRecommendation,
    };
    use std::collections::HashMap;

    /// Regression for the homeboy-action release blocker:
    /// `validate_working_tree_fail_fast` builds an Error with a hint vec
    /// listing the dirty files. That error flows through ValidationCollector,
    /// which must keep the hints on the single-error re-emit path so CI
    /// consumers see *which* files were dirty, not a bare
    /// `Uncommitted changes detected` message.
    ///
    /// This test pins down the round-trip: build the same shape of error
    /// that `validate_working_tree_fail_fast` would produce, push it through
    /// `ValidationCollector::finish`, and assert the dirty file
    /// hints survive in the resulting JSON details.
    #[test]
    fn head_plan_allows_only_the_matching_scoped_release_notes_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        std::fs::create_dir_all(dir.join("packages/fixture")).expect("component directory");
        std::fs::write(
            dir.join("homeboy.json"),
            r#"{
                "id": "fixture",
                "type": "fixture",
                "changelog_target": "CHANGELOG.md",
                "version_targets": [{
                    "file": "packages/fixture/manifest.toml",
                    "pattern": "version = \\\"([0-9.]+)\\\""
                }],
                "scopes": {
                    "release": {"include": ["packages/fixture/**"]}
                }
            }"#,
        )
        .expect("portable config");
        std::fs::write(dir.join("CHANGELOG.md"), "# Changelog\n").expect("changelog");
        std::fs::write(
            dir.join("packages/fixture/manifest.toml"),
            "version = \"1.2.3\"\n",
        )
        .expect("version target");
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "release: fixture-v1.2.3"]);
        git(dir, &["tag", "fixture-v1.2.3"]);
        std::fs::create_dir(dir.join("build")).expect("build directory");
        std::fs::write(
            dir.join("build/fixture-v1.2.3-release-notes.md"),
            "release notes\n",
        )
        .expect("persisted notes");

        let plan_result = plan(
            "fixture",
            &ReleaseOptions {
                path_override: Some(dir.to_string_lossy().to_string()),
                pipeline: ReleasePipelineOptions {
                    head: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        assert!(
            plan_result.is_ok(),
            "matching scoped release notes must not block --head planning: {plan_result:?}"
        );

        std::fs::write(dir.join("build/operator-file"), "operator drift\n")
            .expect("unrelated dirty file");
        let error = plan(
            "fixture",
            &ReleaseOptions {
                path_override: Some(dir.to_string_lossy().to_string()),
                pipeline: ReleasePipelineOptions {
                    head: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect_err("unrelated build files must still block --head planning");
        assert!(error.details.to_string().contains("build/"));
    }

    #[test]
    fn oversized_patch_release_warning_reports_large_patch_scope() {
        let mut recommendation = Some(semver_recommendation("patch", 206));
        let warning = apply_oversized_patch_release_policy(
            &mut recommendation,
            &changelog_plan(206),
            "patch",
            "1.2.3",
            false,
        )
        .expect("large patch release should warn");
        let recommendation = recommendation.expect("recommendation remains available");

        assert!(warning.contains("Patch release range is large"));
        assert!(warning.contains("206 releasable commits"));
        assert!(warning.contains("206 changelog entries"));
        assert!(warning.contains("--bump minor"));
        assert_eq!(recommendation.recommended_bump.as_deref(), Some("minor"));
        assert!(recommendation.is_underbump);
        assert!(recommendation.reasons.iter().any(|reason| {
            reason.contains("release-train-sized patch ranges require a minor bump")
        }));
        let policy = recommendation
            .bump_policy
            .expect("policy signals are structured");
        assert!(!policy.override_used);
        assert_eq!(policy.signals.len(), 2);
    }

    #[test]
    fn oversized_patch_release_escalates_automatic_bump() {
        assert_eq!(oversized_patch_release_bump("patch", 50), "minor");
        assert_eq!(oversized_patch_release_bump("patch", 49), "patch");
        assert_eq!(oversized_patch_release_bump("minor", 50), "minor");
    }

    #[test]
    fn oversized_patch_release_policy_requires_minor_only_for_large_explicit_patches() {
        // (requested, current, commits, changelog entries, expect escalation)
        let cases = [
            ("patch", "1.2.3", 3, 3, false),
            ("patch", "1.2.3", 61, 1, true),
            ("patch", "1.2.3", 1, 61, true),
            ("0.1.3", "0.1.2", 61, 1, true),
            ("none", "1.2.3", 61, 1, false),
        ];

        for (requested, current, commits, entries, escalates) in cases {
            let mut recommendation = Some(semver_recommendation(requested, commits));
            let warning = apply_oversized_patch_release_policy(
                &mut recommendation,
                &changelog_plan(entries),
                requested,
                current,
                false,
            );
            let recommendation = recommendation.expect("recommendation remains available");
            let label = format!("{requested} from {current} ({commits}/{entries})");

            assert_eq!(warning.is_some(), escalates, "{label}");
            assert_eq!(recommendation.is_underbump, escalates, "{label}");
            assert_eq!(
                recommendation.recommended_bump.as_deref(),
                Some(if escalates { "minor" } else { "patch" }),
                "{label}"
            );
            assert_eq!(recommendation.bump_policy.is_some(), escalates, "{label}");
        }
    }

    #[test]
    fn oversized_patch_release_policy_records_force_lower_bump_override() {
        let mut recommendation = Some(semver_recommendation("patch", 61));
        apply_oversized_patch_release_policy(
            &mut recommendation,
            &changelog_plan(1),
            "patch",
            "1.2.3",
            true,
        );

        let policy = recommendation
            .expect("recommendation remains available")
            .bump_policy
            .expect("policy is recorded");
        assert!(policy.override_used);
    }

    fn semver_recommendation(
        requested_bump: &str,
        commit_count: usize,
    ) -> ReleaseSemverRecommendation {
        ReleaseSemverRecommendation {
            latest_tag: Some("v1.2.3".to_string()),
            range: "v1.2.3..HEAD".to_string(),
            commits: (0..commit_count)
                .map(|index| ReleaseSemverCommit {
                    sha: format!("{index:08x}"),
                    subject: format!("fix: change {index}"),
                    commit_type: "fix".to_string(),
                    breaking: false,
                })
                .collect(),
            recommended_bump: Some("patch".to_string()),
            requested_bump: requested_bump.to_string(),
            is_underbump: false,
            reasons: Vec::new(),
            non_conventional_commit_count: 0,
            considered_commit_count: 0,
            bump_policy: None,
        }
    }

    fn changelog_plan(entry_count: usize) -> ReleaseChangelogPlan {
        let mut entries = HashMap::new();
        entries.insert(
            "fixed".to_string(),
            (0..entry_count)
                .map(|index| format!("change {index}"))
                .collect(),
        );

        ReleaseChangelogPlan {
            policy: "generated".to_string(),
            path: "CHANGELOG.md".to_string(),
            dry_run: true,
            entries,
            entry_count,
        }
    }

    use std::path::Path;

    use homeboy_test_support::git::run as git;

    /// Build a local clone whose HEAD is at `v1.0.0` and an "origin" that is
    /// `extra_upstream_commits` ahead, then update tracking refs without
    /// checking out. Returns the local clone path.
    fn stale_checkout_fixture(root: &Path, extra_upstream_commits: usize) -> std::path::PathBuf {
        let origin = root.join("origin");
        let local = root.join("local");
        std::fs::create_dir_all(&origin).expect("origin dir");

        git(&origin, &["init", "-b", "main"]);
        git(&origin, &["config", "user.email", "t@example.com"]);
        git(&origin, &["config", "user.name", "T"]);
        std::fs::write(origin.join("f.txt"), "0\n").expect("seed file");
        std::fs::write(
            origin.join("homeboy.json"),
            r#"{"id":"demo","type":"fixture","version_targets":[{"file":"VERSION","pattern":"([0-9]+\\.[0-9]+\\.[0-9]+)"}]}"#,
        )
        .expect("config");
        std::fs::write(origin.join("VERSION"), "1.0.0\n").expect("version");
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "release: v1.0.0"]);
        git(&origin, &["tag", "v1.0.0"]);

        git(
            &origin,
            &["clone", ".", local.to_str().expect("local path")],
        );
        git(&local, &["config", "user.email", "t@example.com"]);
        git(&local, &["config", "user.name", "T"]);

        for index in 0..extra_upstream_commits {
            std::fs::write(origin.join("f.txt"), format!("{}\n", index + 1)).expect("write");
            git(&origin, &["add", "."]);
            git(&origin, &["commit", "-m", &format!("feat: change {index}")]);
        }

        // Update tracking refs locally (no working-tree move): the local clone
        // now knows origin/main is ahead while HEAD stays at v1.0.0.
        git(&local, &["fetch", "origin"]);
        local
    }

    #[test]
    fn prepared_untagged_release_reports_recovery_without_bumping() {
        use crate::release::{run_command_with_workspace, ReleaseCommandInput};

        let temp = tempfile::tempdir().expect("tempdir");
        let local = stale_checkout_fixture(temp.path(), 0);
        let origin = temp.path().join("origin");
        std::fs::write(
            origin.join("homeboy.json"),
            r#"{"id":"demo","type":"fixture","changelog_target":"CHANGELOG.md","version_targets":[{"file":"VERSION","pattern":"([0-9]+\\.[0-9]+\\.[0-9]+)"}]}"#,
        )
        .expect("config");
        std::fs::write(origin.join("CHANGELOG.md"), "# Changelog\n\n## [1.0.0]\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "fix: repair widget"]);
        std::fs::write(origin.join("VERSION"), "1.0.1\n").unwrap();
        std::fs::write(
            origin.join("CHANGELOG.md"),
            "# Changelog\n\n## [1.0.1] - 2026-09-21\n\n### Fixed\n\n- Repair widget\n\n## [1.0.0]\n",
        )
        .unwrap();
        git(&origin, &["commit", "-qam", "release: v1.0.1"]);
        git(&local, &["pull", "--ff-only"]);
        let path = local.to_str().expect("local path");
        let head = homeboy_core::git::get_head_commit(path).unwrap();
        let (preview, exit_code) = run_command_with_workspace(
            ReleaseCommandInput {
                component_id: "demo".to_string(),
                path_override: Some(path.to_string()),
                dry_run: true,
                ..Default::default()
            },
            None,
        )
        .expect("preview reports a blocked release");
        assert_eq!(exit_code, 1);
        assert_eq!(preview.result.status, "blocked");
        assert_eq!(preview.result.new_version.as_deref(), Some("1.0.1"));
        let message = preview.result.release_summary.join("\n");
        assert!(message.contains("Version 1.0.1 was prepared"), "{message}");
        assert!(message.contains("release was not published"), "{message}");
        assert!(message.contains("--recover --apply"), "{message}");
        assert!(message.contains("--head --apply"), "{message}");

        homeboy_core::test_support::with_isolated_home(|_| {
            let error = run_command_with_workspace(
                ReleaseCommandInput {
                    component_id: "demo".to_string(),
                    path_override: Some(path.to_string()),
                    skip_checks: true,
                    skip_deps_hydration: true,
                    ..Default::default()
                },
                None,
            )
            .expect_err("apply must stop before preparing another version");
            assert!(error.to_string().contains("Version 1.0.1 was prepared"));
        });
        assert_eq!(homeboy_core::git::get_head_commit(path).unwrap(), head);
        assert!(!homeboy_core::git::tag_exists_locally(path, "v1.0.1").unwrap());

        let (recovered, exit_code) = run_command_with_workspace(
            ReleaseCommandInput {
                component_id: "demo".to_string(),
                path_override: Some(path.to_string()),
                recover: true,
                ..Default::default()
            },
            None,
        )
        .expect("recovery creates and pushes the missing tag in the selected checkout");
        assert_eq!(
            exit_code,
            crate::release::workflow_recover::RECOVERY_INCOMPLETE_EXIT_CODE
        );
        assert_eq!(recovered.result.status, "git_recovered");
        assert!(recovered
            .result
            .continuation_command
            .as_deref()
            .is_some_and(|command| command.contains("--head") && command.ends_with("--apply")));
        assert_eq!(homeboy_core::git::get_head_commit(path).unwrap(), head);
        assert_eq!(
            homeboy_core::git::remote_tag_commit(path, "v1.0.1").unwrap(),
            Some(head),
        );
        let tagged = plan(
            "demo",
            &ReleaseOptions {
                path_override: Some(path.to_string()),
                bump_type: "patch".to_string(),
                ..Default::default()
            },
        )
        .expect("tagged release retains the normal skip plan");
        assert!(!tagged.enabled());
    }

    #[test]
    fn stale_descendant_release_plans_a_neutral_superseded_skip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let remote = temp.path().join("remote.git");
        let seed = temp.path().join("seed");
        let stale = temp.path().join("stale");
        let owner = temp.path().join("owner");
        let remote_path = remote.to_string_lossy().to_string();

        git(
            temp.path(),
            &["init", "--bare", "--initial-branch", "main", &remote_path],
        );
        git(temp.path(), &["clone", &remote_path, "seed"]);
        git(&seed, &["config", "user.email", "homeboy@example.test"]);
        git(&seed, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(
            seed.join("homeboy.json"),
            r#"{"id":"fixture","type":"fixture","version_targets":[{"file":"VERSION","pattern":"([0-9]+\\.[0-9]+\\.[0-9]+)"}]}"#,
        )
        .expect("config");
        std::fs::write(seed.join("VERSION"), "0.1.0\n").expect("version");
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-qm", "release: v0.1.0"]);
        git(&seed, &["tag", "v0.1.0"]);
        git(&seed, &["push", "--tags", "origin", "main"]);
        git(temp.path(), &["clone", &remote_path, "stale"]);
        git(temp.path(), &["clone", &remote_path, "owner"]);
        git(&owner, &["config", "user.email", "homeboy@example.test"]);
        git(&owner, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(owner.join("VERSION"), "0.1.1\n").expect("release version");
        git(&owner, &["add", "VERSION"]);
        git(&owner, &["commit", "-qm", "release: v0.1.1"]);
        git(&owner, &["tag", "v0.1.1"]);
        git(&owner, &["push", "--tags", "origin", "main"]);

        let plan = plan(
            "fixture",
            &ReleaseOptions {
                path_override: Some(stale.to_string_lossy().to_string()),
                bump_type: "patch".to_string(),
                ..Default::default()
            },
        )
        .expect("stale release must defer without error");

        assert!(!plan.enabled());
        assert_eq!(
            plan.plan.steps[0]
                .inputs
                .get("reason")
                .and_then(|value| value.as_str()),
            Some("release-superseded")
        );
        assert_eq!(
            std::fs::read_to_string(stale.join("VERSION"))
                .expect("unmutated stale version")
                .trim(),
            "0.1.0"
        );
    }

    #[test]
    fn stale_primary_guard_fails_closed_only_when_checkout_is_behind_upstream() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let behind = stale_checkout_fixture(&dir.path().join("behind"), 2);
        let error = guard_stale_primary("demo", behind.to_str().expect("path"))
            .expect_err("behind checkout must fail closed");
        assert!(
            error.message.contains("stale") || error.message.contains("ahead"),
            "error should explain the stale checkout, got: {}",
            error.message
        );

        let current = stale_checkout_fixture(&dir.path().join("current"), 0);
        assert!(
            guard_stale_primary("demo", current.to_str().expect("path")).is_ok(),
            "an up-to-date checkout at the tag must still skip cleanly"
        );
    }

    #[test]
    fn dry_run_refuses_checkout_behind_upstream_with_unreleased_commits() {
        let temp = tempfile::tempdir().expect("tempdir");
        let local = stale_checkout_fixture(temp.path(), 2);
        // Include one unreleased commit in HEAD, leaving one only in the tracking ref.
        git(&local, &["merge", "--ff-only", "origin/main^"]);
        std::fs::remove_dir_all(temp.path().join("origin")).expect("take origin offline");

        let error = plan(
            "demo",
            &ReleaseOptions {
                path_override: Some(local.to_string_lossy().to_string()),
                bump_type: "minor".to_string(),
                dry_run: true,
                ..Default::default()
            },
        )
        .expect_err("preview must refuse to omit the upstream commit");

        assert_eq!(error.details["field"], "release-stale-checkout");
        assert!(error.message.contains("1 commit(s) behind"), "{error}");
        assert!(error.message.contains("git pull --ff-only"), "{error}");
    }

    #[test]
    fn dry_run_plans_reachable_external_release_reconciliation_without_mutation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        std::fs::write(
            dir.join("homeboy.json"),
            r#"{"id":"fixture","type":"fixture","version_targets":[{"file":"VERSION","pattern":"([0-9]+\\.[0-9]+\\.[0-9]+)"},{"file":"package.json","pattern":"\"version\"\\s*:\\s*\"([0-9.]+)\""}],"changelog_target":"CHANGELOG.md"}"#,
        ).expect("config");
        std::fs::write(dir.join("VERSION"), "1.2.3\n").expect("version");
        std::fs::write(dir.join("package.json"), r#"{"version":"1.2.3"}"#).expect("package");
        std::fs::write(dir.join("CHANGELOG.md"), "# Changelog\n").expect("changelog");
        // Name the branch explicitly. A bare `git init` takes whatever
        // `init.defaultBranch` says, which is `master` unless the host
        // configured otherwise -- so this fixture produced `master` on CI and
        // `main` only for developers who had set it. The planner then refused:
        // "Refusing to plan release push from branch 'master' because the repo
        // default branch is 'main'". The branch under test is part of the
        // fixture, not of the host's git config.
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "chore: initial"]);
        git(dir, &["tag", "v1.2.4"]);
        std::fs::write(dir.join("work.txt"), "fix\n").expect("work");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "fix: follow-up"]);

        let plan = plan(
            "fixture",
            &ReleaseOptions {
                path_override: Some(dir.to_string_lossy().to_string()),
                bump_type: "patch".to_string(),
                dry_run: true,
                ..Default::default()
            },
        )
        .expect("reachable external release plans");

        let reconcile = plan
            .plan
            .steps
            .iter()
            .find(|step| step.id == "version.reconcile")
            .expect("dry-run exposes reconciliation");
        assert_eq!(
            reconcile.inputs.get("from"),
            Some(&serde_json::json!("1.2.3"))
        );
        assert_eq!(
            reconcile.inputs.get("to"),
            Some(&serde_json::json!("1.2.4"))
        );
        let version = plan
            .plan
            .steps
            .iter()
            .find(|step| step.id == "version")
            .expect("version step");
        assert_eq!(
            version.inputs.get("from"),
            Some(&serde_json::json!("1.2.4"))
        );
        assert_eq!(version.inputs.get("to"), Some(&serde_json::json!("1.2.5")));
        assert_eq!(
            std::fs::read_to_string(dir.join("VERSION"))
                .expect("unmutated version")
                .trim(),
            "1.2.3"
        );
        assert!(std::fs::read_to_string(dir.join("package.json"))
            .expect("unmutated package")
            .contains("1.2.3"));
    }
}
