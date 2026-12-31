use super::super::workflow::{
    finish_scoped_lint_run_dir, run_main_lint_workflow, run_self_check_lint_workflow,
};
use super::{component, lint_args};
use homeboy_core::component::{Component, ComponentScriptsConfig, ScopedExtensionConfig};
use homeboy_core::engine::run_dir::RunDir;
use std::collections::HashMap;
use std::path::Path;

/// Run `git` in `dir`, asserting success and returning trimmed stdout.
#[test]
fn test_run_self_check_lint_workflow() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("lint.sh"), "printf lint-ok\n")
        .expect("script should be written");

    let mut component = Component::new(
        "fixture".to_string(),
        dir.path().to_string_lossy().to_string(),
        "".to_string(),
        None,
    );
    component.scripts = Some(ComponentScriptsConfig {
        lint: vec!["sh lint.sh".to_string()],
        test: Vec::new(),
        build: Vec::new(),
        bench_compare: Vec::new(),
        deps: Vec::new(),
    });

    let result = run_self_check_lint_workflow(&component, dir.path(), "fixture".to_string(), false)
        .expect("lint self-check should run");

    assert_eq!(result.status, "passed");
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.component, "fixture");
}

#[test]
fn test_run_main_lint_workflow() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let dir = tempfile::tempdir().expect("temp dir");
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(dir.path())
            .output()
            .expect("git init should run");
        let run_dir = RunDir::create().expect("run dir");
        let mut args = lint_args();
        args.changed_only = true;

        let result = run_main_lint_workflow(
            &component(&dir.path().to_string_lossy()),
            dir.path(),
            args,
            &run_dir,
        )
        .expect("unchanged git repo should skip lint runner");

        assert_eq!(result.status, "passed");
        assert_eq!(result.exit_code, 0);
        assert!(result.findings.is_none());
    });
}

fn routed_lint_component(home: &Path, source: &Path, script: &str) -> Component {
    let extension_dir = home.join(".config/homeboy/extensions/routed-lint-fixture");
    std::fs::create_dir_all(&extension_dir).expect("extension dir");
    std::fs::write(
        extension_dir.join("routed-lint-fixture.json"),
        r#"{
            "name":"Routed lint fixture",
            "version":"1.0.0",
            "structured_sidecars":{
                "lint.findings":true,
                "lint.producers":true
            },
            "lint":{
                "extension_script":"lint.sh",
                "changed_file_routes":[
                    {"extensions":["php"],"step":"php"},
                    {"extensions":["js"],"step":"js"}
                ]
            }
        }"#,
    )
    .expect("extension manifest");
    homeboy_test_support::write_executable(extension_dir.join("lint.sh"), script, 0o755)
        .expect("lint script");

    Component {
        id: "fixture".to_string(),
        local_path: source.to_string_lossy().to_string(),
        extensions: Some(HashMap::from([(
            "routed-lint-fixture".to_string(),
            ScopedExtensionConfig::default(),
        )])),
        ..Default::default()
    }
}

#[test]
fn extension_and_self_check_lint_run_together_and_report_failure() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        let mut component = routed_lint_component(
            home.path(),
            source.path(),
            "#!/bin/sh\nprintf '[]' > \"$HOMEBOY_LINT_FINDINGS_FILE\"\nprintf extension > \"$HOMEBOY_COMPONENT_PATH/extension-ran\"\n",
        );
        component.scripts = Some(ComponentScriptsConfig {
            lint: vec!["test -f extension-ran && printf checked > self-check-ran".into()],
            ..Default::default()
        });
        let run = || {
            let mut args = lint_args();
            args.json_summary = true;
            run_main_lint_workflow(&component, source.path(), args, &RunDir::create().unwrap())
                .unwrap()
        };
        let passed = run();
        assert_eq!(passed.exit_code, 0);
        assert!(source.path().join("self-check-ran").exists());

        component.scripts.as_mut().unwrap().lint = vec!["exit 7".into()];
        let mut args = lint_args();
        args.json_summary = true;
        let failed =
            run_main_lint_workflow(&component, source.path(), args, &RunDir::create().unwrap())
                .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.exit_code, 1);
        let findings = failed.findings.unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category.as_deref(), Some("self-check"));
        assert!(findings[0].message.contains("exit 7"));
        assert!(findings[0].message.contains("code 7"));
        assert!(failed.summary.is_some());
        assert!(!failed.harness_error);

        // The same command failure is baseline debt, including exit codes >1.
        let mut save = lint_args();
        save.baseline_flags.baseline = true;
        run_main_lint_workflow(&component, source.path(), save, &RunDir::create().unwrap())
            .unwrap();
        let known = run_main_lint_workflow(
            &component,
            source.path(),
            lint_args(),
            &RunDir::create().unwrap(),
        )
        .unwrap();
        assert_eq!(known.exit_code, 0);
        assert!(known.baseline_comparison.is_some());
    });
}

/// Changed files under a nested component belong to it: the outer
/// component's runners never receive them, even when they are its only
/// changes.
#[test]
fn changed_files_in_nested_components_stay_out_of_scope() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("nested/src")).unwrap();
        std::fs::write(source.path().join("nested/homeboy.json"), "{}").unwrap();
        let marker = source.path().join("linted");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$HOMEBOY_LINT_GLOB\" >> '{}'\nprintf '[]' > \"$HOMEBOY_LINT_FINDINGS_FILE\"\n",
                marker.display()
            ),
        );
        for (changed, expected) in [
            (vec!["nested/src/Foo.php"], None),
            (vec!["nested/src/Foo.php", "owned.php"], Some("owned.php")),
        ] {
            let _ = std::fs::remove_file(&marker);
            let mut args = routed_lint_args();
            args.precomputed_changed_files =
                Some(changed.iter().map(|file| file.to_string()).collect());
            let result =
                run_main_lint_workflow(&component, source.path(), args, &RunDir::create().unwrap())
                    .unwrap();
            assert_eq!(result.exit_code, 0, "{changed:?}");
            let linted = std::fs::read_to_string(&marker).unwrap_or_default();
            assert!(!linted.contains("nested"), "{changed:?}: {linted}");
            assert_eq!(
                linted.contains("owned.php"),
                expected.is_some(),
                "{changed:?}: {linted}"
            );
        }
    });
}

#[test]
fn scoped_empty_extension_still_runs_component_self_check() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        let mut component =
            routed_lint_component(home.path(), source.path(), "#!/bin/sh\nexit 99\n");
        component.scripts = Some(ComponentScriptsConfig {
            lint: vec!["exit 3".into()],
            ..Default::default()
        });
        let mut args = routed_lint_args();
        args.precomputed_changed_files = Some(Vec::new());
        let result =
            run_main_lint_workflow(&component, source.path(), args, &RunDir::create().unwrap())
                .unwrap();
        assert_eq!(result.exit_code, 1);
        assert_eq!(
            result.findings.unwrap()[0].category.as_deref(),
            Some("self-check")
        );
    });
}

fn routed_lint_args() -> super::super::types::LintRunWorkflowArgs {
    let mut args = lint_args();
    args.changed_since = Some("v1.0.0".to_string());
    args.precomputed_changed_files =
        Some(vec!["legacy.php".to_string(), "assets/app.js".to_string()]);
    args.json_summary = true;
    args
}

fn producer_sidecar_paths(
    workflow: &super::super::types::LintRunWorkflowResult,
) -> Vec<std::path::PathBuf> {
    workflow
        .producer_summaries
        .iter()
        .filter_map(|producer| producer.source.as_ref()?.path.as_ref())
        .map(std::path::PathBuf::from)
        .collect()
}

#[test]
fn multi_route_lint_aggregates_later_route_findings() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
if [ "$HOMEBOY_STEP" = "php" ]; then
  printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
  exit 0
fi
printf '[{"tool":"eslint","message":"later route finding","fingerprint":"later","file":"assets/app.js"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
exit 1
"#,
        );
        let run_dir = RunDir::create().expect("run dir");

        let workflow =
            run_main_lint_workflow(&component, source.path(), routed_lint_args(), &run_dir)
                .expect("workflow result");

        assert_eq!(workflow.status, "failed");
        assert_eq!(workflow.exit_code, 1);
        let findings = workflow.findings.as_ref().expect("findings");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].message, "later route finding");
        assert_eq!(workflow.producer_summaries[1].step.as_deref(), Some("js"));
        assert!(producer_sidecar_paths(&workflow)
            .iter()
            .all(|path| path.is_file()));
    });
}

#[test]
fn full_scope_baseline_writer_and_reader_share_the_same_provenance() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '[{"tool":"eslint","message":"known finding","fingerprint":"known","file":"src/lib.rs"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
exit 1
"#,
        );

        let mut save_args = lint_args();
        save_args.baseline_flags.baseline = true;
        run_main_lint_workflow(
            &component,
            source.path(),
            save_args,
            &RunDir::create().unwrap(),
        )
        .expect("save baseline through the live workflow");
        let workflow = run_main_lint_workflow(
            &component,
            source.path(),
            lint_args(),
            &RunDir::create().expect("run dir"),
        )
        .expect("workflow result");

        assert_eq!(workflow.status, "passed");
        assert_eq!(workflow.exit_code, 0);
        let provenance = workflow
            .baseline_provenance
            .as_ref()
            .expect("baseline provenance");
        assert!(provenance.compared);
        assert_eq!(
            provenance.resolution,
            crate::extension::lint::baseline::LintBaselineResolution::Scoped
        );
        assert!(provenance.baseline_key.starts_with("lint:"));
    });
}

#[test]
fn lint_ratchet_only_persists_complete_full_scope_improvements() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        let component = routed_lint_component(
            home.path(),
            root,
            r#"#!/bin/sh
set -eu
cp "$HOMEBOY_COMPONENT_PATH/findings.json" "$HOMEBOY_LINT_FINDINGS_FILE"
cp "$HOMEBOY_COMPONENT_PATH/producers.json" "$HOMEBOY_LINT_PRODUCERS_FILE"
exit "$(cat "$HOMEBOY_COMPONENT_PATH/exit-code")"
"#,
        );
        let run = |args| {
            run_main_lint_workflow(&component, root, args, &RunDir::create().unwrap()).unwrap()
        };
        let evidence = |ids: &[&str], status, code| {
            let findings: Vec<_> = ids
                .iter()
                .map(|id| {
                    serde_json::json!({
                        "tool": "phpcs", "message": id, "fingerprint": id, "file": "example.php"
                    })
                })
                .collect();
            std::fs::write(
                root.join("findings.json"),
                serde_json::to_vec(&findings).unwrap(),
            )
            .unwrap();
            std::fs::write(
                root.join("producers.json"),
                serde_json::json!([
                    {"tool": "phpcs", "status": status, "finding_count": ids.len()}
                ])
                .to_string(),
            )
            .unwrap();
            std::fs::write(root.join("exit-code"), code).unwrap();
        };
        let config = root.join("homeboy.json");
        let stored = || std::fs::read(&config).unwrap();
        let mut ratchet = lint_args();
        ratchet.baseline_flags.ratchet = true;
        let mut save = lint_args();
        save.baseline_flags.baseline = true;

        evidence(&["keep", "resolve"], "failed", "1");
        assert!(run(ratchet.clone()).baseline_comparison.is_none());
        assert!(!config.exists());
        let provenance = run(save.clone()).baseline_provenance.unwrap();
        let original = stored();
        run(ratchet.clone());
        assert_eq!(stored(), original, "equal run must not write");

        evidence(&["new"], "failed", "1");
        assert_eq!(run(ratchet.clone()).exit_code, 1);
        assert_eq!(stored(), original, "new fingerprint blocks the ratchet");

        evidence(&[], "error", "2");
        assert_ne!(run(ratchet.clone()).exit_code, 0);
        assert_eq!(stored(), original, "hard error must not write");
        evidence(&[], "skipped", "0");
        run(ratchet.clone());
        assert_eq!(stored(), original, "skipped producer must not write");
        evidence(&[], "passed", "0");
        std::fs::write(root.join("findings.json"), "").unwrap();
        run(ratchet.clone());
        assert_eq!(stored(), original, "blank sidecar must not write");

        evidence(&["keep"], "failed", "1");
        let mut ignored = ratchet.clone();
        ignored.baseline_flags.ignore_baseline = true;
        assert!(run(ignored).baseline_comparison.is_none());
        assert_eq!(stored(), original, "ignored baseline must not write");

        let mut file_scope = save;
        file_scope.file = Some("example.php".into());
        let scoped_provenance = run(file_scope.clone()).baseline_provenance.unwrap();
        let with_scoped_baseline = stored();
        evidence(&[], "passed", "0");
        file_scope.baseline_flags = ratchet.baseline_flags.clone();
        assert_eq!(
            run(file_scope)
                .baseline_comparison
                .unwrap()
                .resolved_fingerprints,
            ["keep"]
        );
        assert_eq!(
            stored(),
            with_scoped_baseline,
            "scoped ratchet must not write"
        );

        evidence(&["keep"], "failed", "1");
        let comparison = run(ratchet.clone()).baseline_comparison.unwrap();
        assert_eq!(comparison.resolved_fingerprints, ["resolve"]);
        let load =
            |scope| crate::extension::lint::baseline::load_baseline_for_scope(root, scope).unwrap();
        assert_eq!(load(&provenance).known_fingerprints, ["keep"]);
        assert_eq!(load(&scoped_provenance).known_fingerprints, ["keep"]);

        evidence(&[], "passed", "0");
        assert_eq!(run(ratchet).exit_code, 0);
        let baseline = load(&provenance);
        assert!(baseline.known_fingerprints.is_empty());
        assert_eq!(baseline.item_count, 0);
    });
}

#[test]
fn unscoped_record_does_not_grant_baseline_comparison_authority() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        let bytes = serde_json::to_vec(&serde_json::json!({"baselines":{"lint":{
            "created_at":"2026-10-06T00:00:00Z", "context_id":"obsolete", "item_count":1,
            "known_fingerprints":["known"], "metadata":{"findings_count":1}
        }}}))
        .unwrap();
        let path = source.path().join("homeboy.json");
        std::fs::write(&path, &bytes).unwrap();
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '[{"tool":"phpcs","message":"known finding","fingerprint":"known","file":"src/lib.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
printf '[{"tool":"phpcs","status":"passed","finding_count":1}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
exit 1
"#,
        );
        let workflow = run_main_lint_workflow(
            &component,
            source.path(),
            lint_args(),
            &RunDir::create().unwrap(),
        )
        .unwrap();
        assert!(workflow.baseline_comparison.is_none());
        let provenance = workflow.baseline_provenance.unwrap();
        assert!(!provenance.compared);
        assert_eq!(
            provenance.resolution,
            crate::extension::lint::baseline::LintBaselineResolution::Unavailable
        );
        assert!(provenance.baseline_key.starts_with("lint:"));
        assert!(
            crate::extension::lint::baseline::stored_known_fingerprints(source.path()).is_empty()
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    });
}

#[test]
fn scoped_empty_full_baseline_still_blocks_a_genuine_increase() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let provenance = crate::extension::lint::baseline::LintBaselineProvenance::new(
            Vec::new(),
            vec!["phpcs".to_string()],
            "full",
            None,
            false,
            None,
            None,
        );
        crate::extension::lint::baseline::save_baseline_for_scope(
            source.path(),
            "scoped",
            &[],
            &provenance,
        )
        .expect("save scoped empty baseline");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '[{"tool":"phpcs","message":"introduced warning","fingerprint":"introduced","file":"src/lib.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
printf '[{"tool":"phpcs","status":"passed","finding_count":1}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
exit 1
"#,
        );

        let workflow = run_main_lint_workflow(
            &component,
            source.path(),
            lint_args(),
            &RunDir::create().expect("run dir"),
        )
        .expect("workflow result");

        assert_eq!(workflow.status, "failed");
        assert_eq!(workflow.exit_code, 1);
        assert!(workflow
            .baseline_comparison
            .as_ref()
            .is_some_and(|comparison| comparison.new_items.len() == 1));
        assert_eq!(
            workflow
                .baseline_provenance
                .as_ref()
                .map(|provenance| &provenance.resolution),
            Some(&crate::extension::lint::baseline::LintBaselineResolution::Scoped)
        );
    });
}

#[test]
fn changed_since_missing_component_path_uses_empty_baseline() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let git = |args: &[&str]| homeboy_test_support::git::output(source.path(), args);
        git(&["init", "-q"]);
        git(&["config", "user.email", "homeboy@example.com"]);
        git(&["config", "user.name", "Homeboy Test"]);
        std::fs::write(source.path().join("plugin.php"), "<?php // warning\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "plugin at repository root"]);
        let base = git(&["rev-parse", "HEAD"]);
        let path = source.path().join("plugins/data-machine");
        std::fs::create_dir_all(&path).unwrap();
        git(&["mv", "plugin.php", "plugins/data-machine/plugin.php"]);
        std::fs::write(path.join("plugin.php"), "<?php // new warning after move\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "move plugin"]);
        let component = routed_lint_component(
            home.path(),
            &path,
            r#"#!/bin/sh
printf '[{"tool":"phpcs","message":"warning","fingerprint":"new","file":"plugin.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
printf '[{"tool":"phpcs","status":"passed","finding_count":1}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
exit 1
"#,
        );
        let mut args = lint_args();
        args.changed_since = Some(base.clone());
        args.precomputed_changed_files = Some(vec!["plugins/data-machine/plugin.php".to_string()]);
        let result =
            run_main_lint_workflow(&component, &path, args.clone(), &RunDir::create().unwrap())
                .expect("normal lint result for moved component");
        assert_eq!(result.exit_code, 1);
        // Call the baseline materializer directly too: the outer workflow's
        // fallback must not hide an extension invocation failure here.
        let (comparison, exit, provenance) =
            super::super::workflow::process_changed_since_baseline(
                &component,
                &path,
                &args,
                result.baseline_provenance.as_ref().unwrap(),
                result.findings.as_ref().unwrap(),
            )
            .expect("missing path is an empty baseline, not an extension error");
        assert!(comparison.unwrap().drift_increased);
        assert_eq!(exit, Some(1));
        assert!(provenance.compared);
        assert_eq!(provenance.base_ref, Some(base));
        assert_eq!(
            provenance.resolution,
            crate::extension::lint::baseline::LintBaselineResolution::GitBase
        );
        assert_eq!(
            git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    });
}

#[test]
fn accepted_pr_finding_stays_accepted_on_full_default_branch_run() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let run_git = |args: &[&str]| {
            homeboy_test_support::git::output(source.path(), args);
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "homeboy@example.com"]);
        run_git(&["config", "user.name", "Homeboy Test"]);
        std::fs::write(
            source.path().join("legacy.php"),
            "<?php // standing warning\n",
        )
        .expect("base source");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base"]);
        run_git(&["branch", "baseline"]);
        std::fs::write(
            source.path().join("legacy.php"),
            "<?php // standing warning\n// harmless change\n",
        )
        .expect("candidate source");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "candidate"]);
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '[{"tool":"phpcs","message":"standing warning","fingerprint":"standing","file":"legacy.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
printf '[{"tool":"phpcs","status":"passed","finding_count":1}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
exit 1
"#,
        );

        let mut pr_args = lint_args();
        pr_args.changed_since = Some("baseline".to_string());
        pr_args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        let pr = run_main_lint_workflow(
            &component,
            source.path(),
            pr_args,
            &RunDir::create().expect("PR run dir"),
        )
        .expect("PR workflow result");
        let push = run_main_lint_workflow(
            &component,
            source.path(),
            lint_args(),
            &RunDir::create().expect("push run dir"),
        )
        .expect("push workflow result");

        assert_eq!((pr.status.as_str(), pr.exit_code), ("passed", 0));
        assert_eq!((push.status.as_str(), push.exit_code), ("passed", 0));
        assert_eq!(
            pr.baseline_provenance
                .as_ref()
                .map(|provenance| &provenance.resolution),
            Some(&crate::extension::lint::baseline::LintBaselineResolution::GitBase)
        );
        assert_eq!(
            push.baseline_provenance
                .as_ref()
                .map(|provenance| &provenance.resolution),
            Some(&crate::extension::lint::baseline::LintBaselineResolution::Unavailable)
        );
    });
}

#[test]
fn changed_since_baseline_reuses_installed_dependencies() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        homeboy_test_support::git::output(root, &["init", "-q"]);
        homeboy_test_support::git::output(root, &["config", "user.email", "homeboy@example.com"]);
        homeboy_test_support::git::output(root, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(root.join(".gitignore"), "/installed/\n").unwrap();
        std::fs::write(root.join("fixture.lock"), "locked\n").unwrap();
        std::fs::write(root.join("legacy.php"), "<?php // base\n").unwrap();
        std::fs::write(
            root.join("homeboy.json"),
            r#"{"id":"fixture","deps":{
                "schema":"homeboy-extension/dependency-adapter-manifest/v1",
                "id":"fixture", "version":1, "ecosystem":"fixture",
                "project_signals":{"root_files":["fixture.lock"]},
                "lockfile_priority":["fixture.lock"],
                "package_managers":[{
                    "id":"fixture", "selection":{"priority":1,"default":true},
                    "commands":{"install":{"command":"false"}},
                    "outputs":[{"kind":"directory","path":"installed"}]
                }]
            }}"#,
        )
        .unwrap();
        homeboy_test_support::git::output(root, &["add", "."]);
        homeboy_test_support::git::output(root, &["commit", "-qm", "base"]);
        homeboy_test_support::git::output(root, &["branch", "baseline"]);
        std::fs::write(root.join("legacy.php"), "<?php // candidate\n").unwrap();
        homeboy_test_support::git::output(root, &["commit", "-qam", "candidate"]);
        std::fs::create_dir(root.join("installed")).unwrap();
        std::fs::write(root.join("installed/dependency"), "installed\n").unwrap();

        let component = routed_lint_component(
            home.path(),
            root,
            r#"#!/bin/sh
printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
test -f "$HOMEBOY_COMPONENT_PATH/installed/dependency" || exit 2
"#,
        );
        let mut args = lint_args();
        args.changed_since = Some("baseline".into());
        args.baseline_flags.ratchet = true;
        args.precomputed_changed_files = Some(vec!["legacy.php".into()]);
        let run =
            || run_main_lint_workflow(&component, root, args.clone(), &RunDir::create().unwrap());
        let result = run().expect("comparison checkout should reuse the candidate install");
        assert_eq!((result.status.as_str(), result.exit_code), ("passed", 0));
        assert!(result.baseline_provenance.unwrap().compared);

        // A different lockfile forces the baseline installer, which is set to fail.
        std::fs::write(root.join("fixture.lock"), "different\n").unwrap();
        let error = run().expect_err("mismatched dependencies must not be reused");
        assert_eq!(error.code, homeboy_core::ErrorCode::DependencyStepFailed);
        assert!(error.message.contains("changed-since baseline checkout"));
        assert!(error.message.contains("install exited with code"));
    });
}

#[test]
fn changed_since_comparison_hydrates_extension_dependencies_in_isolated_home() {
    homeboy_core::test_support::with_isolated_home(|home| {
        use homeboy_core::test_support::EnvVarGuard;

        crate::extension::component_script::register_component_script_runner();
        let runner = tempfile::tempdir().unwrap();
        let cache = runner.path().join("runtime/tmp");
        let _cache_root = EnvVarGuard::set(crate::deps::DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV, &cache);
        let _cache_override = EnvVarGuard::unset("FIXTURE_DOWNLOAD_CACHE");
        let _tmp = EnvVarGuard::set("TMPDIR", home.path());
        let root = runner.path().join("candidate");
        std::fs::create_dir(&root).unwrap();
        homeboy_test_support::git::output(&root, &["init", "-q"]);
        homeboy_test_support::git::output(&root, &["config", "user.email", "homeboy@example.com"]);
        homeboy_test_support::git::output(&root, &["config", "user.name", "Homeboy Test"]);
        for (file, contents) in [
            (".gitignore", "/vendor/\n"),
            ("composer.json", "{}\n"),
            ("composer.lock", "locked\n"),
            ("legacy.php", "<?php // base\n"),
        ] {
            std::fs::write(root.join(file), contents).unwrap();
        }
        homeboy_test_support::git::output(&root, &["add", "."]);
        homeboy_test_support::git::output(&root, &["commit", "-qm", "base"]);
        homeboy_test_support::git::output(&root, &["branch", "baseline"]);
        std::fs::write(root.join("legacy.php"), "<?php // candidate\n").unwrap();
        homeboy_test_support::git::output(&root, &["commit", "-qam", "candidate"]);
        std::fs::create_dir(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/autoload.php"), "candidate\n").unwrap();

        let component = routed_lint_component(
            home.path(),
            &root,
            r#"#!/bin/sh
printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
test -f "$HOMEBOY_COMPONENT_PATH/vendor/autoload.php" || exit 2
"#,
        );
        let extension = home
            .path()
            .join(".config/homeboy/extensions/routed-lint-fixture");
        let manifest = extension.join("routed-lint-fixture.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        config["deps"] = serde_json::json!({"extension_script": "deps.sh"});
        std::fs::write(manifest, config.to_string()).unwrap();
        homeboy_test_support::write_executable(
            extension.join("deps.sh"),
            r#"#!/bin/sh
case "$1" in
    status) echo '{"package_manager":"fixture"}' ;;
    install-command)
        printf '{"command":["sh","%s","install"],"cache_key_files":["composer.json","composer.lock"],"outputs":[{"kind":"file","path":"vendor/autoload.php"}],"download_cache":{"env":"FIXTURE_DOWNLOAD_CACHE"}}\n' "$0"
        ;;
    install)
        set -eu
        test -d "$FIXTURE_DOWNLOAD_CACHE"
        case "$(pwd -P)" in "$(cd "$HOME" && pwd -P)"/*/base) ;; *) exit 3 ;; esac
        mkdir -p vendor
        printf '%s\n' "$HOME" > "$FIXTURE_DOWNLOAD_CACHE/install-home"
        printf 'fallback\n' > vendor/autoload.php
        ;;
    *) exit 2 ;;
esac
"#,
            0o755,
        )
        .unwrap();

        let run = || {
            let mut args = lint_args();
            args.changed_since = Some("baseline".into());
            args.baseline_flags.ratchet = true;
            args.precomputed_changed_files = Some(vec!["legacy.php".into()]);
            let result =
                run_main_lint_workflow(&component, &root, args, &RunDir::create().unwrap())
                    .unwrap();
            assert_eq!((result.status.as_str(), result.exit_code), ("passed", 0));
            assert!(result.baseline_provenance.unwrap().compared);
        };
        run();
        assert!(
            !cache.exists(),
            "matching lockfiles should not need an install"
        );

        std::fs::write(root.join("composer.lock"), "different\n").unwrap();
        run();
        assert_eq!(
            std::fs::read_to_string(
                cache.join("cache-dependency-download-66697874757265/install-home")
            )
            .unwrap()
            .trim(),
            home.path().to_str().unwrap()
        );
    });
}

/// A repo whose committed `config` breaks the PHPStan stand-in when it says
/// `broken`, and whose `finding` file names the tool that reports one.
fn run_lint_against_base(
    base_config: &str,
    candidate_config: &str,
    [base_finding, candidate_finding]: [Option<&str>; 2],
) -> (crate::extension::lint::LintCommandOutput, usize) {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let git = |args: &[&str]| homeboy_test_support::git::output(source.path(), args);
        let write = |file: &str, text: &str| {
            std::fs::write(source.path().join(file), text).expect("fixture file")
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "homeboy@example.com"]);
        git(&["config", "user.name", "Homeboy Test"]);
        write("legacy.php", "<?php // base\n");
        write("config", base_config);
        write("finding", base_finding.unwrap_or_default());
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["branch", "baseline"]);
        write("legacy.php", "<?php // candidate\n");
        write("config", candidate_config);
        write("finding", candidate_finding.unwrap_or_default());
        git(&["commit", "-qam", "candidate"]);

        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
echo run >> "$HOME/lint-runs"
cd "$HOMEBOY_COMPONENT_PATH"
printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
if grep -q broken config; then
  echo 'homeboy-extension-runner unavailable: unrelated notice' >&2
  echo "In NeonCachedFileReader.php line 45: Duplicated key 'scanFiles'" >&2
  printf '[{"tool":"phpcs","status":"passed","finding_count":0},{"tool":"phpstan","status":"error","finding_count":0,"metadata":{"reason":"Duplicated key scanFiles (config: %s/config)"}}]' "$PWD" > "$HOMEBOY_LINT_PRODUCERS_FILE"
  exit 2
fi
tool="$(cat finding)"
if [ -n "$tool" ]; then
  printf '[{"tool":"%s","message":"found","fingerprint":"found","file":"legacy.php"}]' "$tool" > "$HOMEBOY_LINT_FINDINGS_FILE"
  exit 1
fi
printf '[{"tool":"phpcs","status":"passed","finding_count":0},{"tool":"phpstan","status":"passed","finding_count":0}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
"#,
        );
        let mut args = lint_args();
        args.changed_since = Some("baseline".to_string());
        args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        let result =
            run_main_lint_workflow(&component, source.path(), args, &RunDir::create().unwrap())
                .expect("workflow result");
        let runs = std::fs::read_to_string(home.path().join("lint-runs")).unwrap();
        (
            crate::extension::lint::report::from_main_workflow(result).0,
            runs.lines().count(),
        )
    })
}

#[test]
fn clean_candidate_does_not_lint_the_base() {
    let (output, runs) = run_lint_against_base("broken", "ok", [None, None]);

    assert_eq!(runs, 1);
    assert_eq!((output.status.as_str(), output.exit_code), ("passed", 0));
    assert!(output.failure.is_none());
    assert!(output.baseline_comparison.is_none());
    let provenance = output.baseline_provenance.unwrap();
    assert_eq!(provenance["resolution"], "not_needed");
    assert_eq!(provenance["compared"], false);
    assert!(provenance.get("base_failure").is_none());
    let hints = output.hints.unwrap_or_default().join("\n");
    assert!(!hints.contains("the base's own lint config"), "{hints}");
    assert!(!hints.contains("Save lint baseline"), "{hints}");
}

#[test]
fn candidate_finding_still_lints_the_base() {
    let (output, runs) = run_lint_against_base("ok", "ok", [Some("phpcs"); 2]);

    assert_eq!(runs, 2);
    assert_eq!((output.status.as_str(), output.exit_code), ("passed", 0));
    assert!(!output.baseline_comparison.unwrap().drift_increased);
    let provenance = output.baseline_provenance.unwrap();
    assert_eq!(provenance["resolution"], "git_base");
    assert_eq!(provenance["compared"], true);
}

#[test]
fn lint_reports_candidate_and_base_passes() {
    use std::process::Command;

    const FIXTURE: &str = "HOMEBOY_TEST_LINT_PHASE_FIXTURE";
    if let Ok(scenario) = std::env::var(FIXTURE) {
        let finding = (scenario != "clean").then_some("phpcs");
        run_lint_against_base("ok", "ok", [finding; 2]);
        return;
    }

    let test = crate::test_support::harness_test_name(
        module_path!(),
        "lint_reports_candidate_and_base_passes",
    );
    for (scenario, expected) in [
        ("finding", &["lint.candidate", "lint.base"][..]),
        ("clean", &["lint.candidate"][..]),
        ("outside-gate", &[][..]),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &test, "--nocapture"])
            .env(FIXTURE, scenario);
        if scenario == "outside-gate" {
            command.env_remove("HOMEBOY_GATE_ARTIFACT_HANDOFF");
        } else {
            command.env("HOMEBOY_GATE_ARTIFACT_HANDOFF", "1");
        }
        let output = crate::test_support::run_child_test(&mut command, &test);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{scenario}: {stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("homeboy-gate-phase"));
        let phases: Vec<_> = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("homeboy-gate-phase name="))
            .map(|marker| {
                let (name, seconds) = marker.split_once(" seconds=").unwrap();
                assert!(seconds
                    .parse::<f64>()
                    .is_ok_and(|s| s.is_finite() && s >= 0.0));
                name
            })
            .collect();
        assert_eq!(phases, expected, "{scenario}: {stderr}");
    }
}

#[test]
fn findings_an_invalid_base_cannot_judge_are_baseline_invalid() {
    let (output, _) = run_lint_against_base("broken", "ok", [None, Some("phpstan")]);

    assert_eq!((output.status.as_str(), output.exit_code), ("error", 2));
    let failure = output.failure.unwrap();
    assert_eq!(
        serde_json::to_value(&failure.category).unwrap(),
        "baseline_invalid"
    );
    let provenance = output.baseline_provenance.unwrap();
    assert_eq!(provenance["resolution"], "baseline_invalid");
    assert_eq!(provenance["compared"], false);
    for text in [
        "phpstan: Duplicated key scanFiles (config: config)",
        "Base output tail:",
        "In NeonCachedFileReader.php line 45: Duplicated key 'scanFiles'",
    ] {
        assert!(failure.summary.contains(text), "{}", failure.summary);
    }
}

#[test]
fn findings_from_a_producer_the_base_did_measure_still_fail_the_candidate() {
    let (output, _) = run_lint_against_base("broken", "ok", [None, Some("phpcs")]);

    assert_eq!((output.status.as_str(), output.exit_code), ("failed", 1));
    assert_eq!(
        output.failure.unwrap().category,
        homeboy_extension_contract::PhaseFailureCategory::Findings
    );
}

#[test]
fn candidate_analyzer_failure_is_a_tool_error_with_its_own_cause() {
    for base in ["ok", "broken"] {
        let (output, _) = run_lint_against_base(base, "broken", [None, None]);

        assert_eq!((output.status.as_str(), output.exit_code), ("error", 2));
        let failure = output.failure.unwrap();
        assert_eq!(
            failure.category,
            homeboy_extension_contract::PhaseFailureCategory::Infrastructure
        );
        assert!(
            failure
                .summary
                .contains("phpstan unavailable: Duplicated key scanFiles"),
            "{}",
            failure.summary
        );
    }
}

/// A base run that declares no producer measured nothing at all.
#[test]
fn wholly_unmeasured_git_base_does_not_fail_a_clean_candidate() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let run_git = |args: &[&str]| homeboy_test_support::git::output(source.path(), args);
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "homeboy@example.com"]);
        run_git(&["config", "user.name", "Homeboy Test"]);
        let file = source.path().join("legacy.php");
        std::fs::write(&file, "<?php // base\n").expect("base source");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base"]);
        run_git(&["branch", "baseline"]);
        std::fs::write(&file, "<?php // candidate\n").expect("candidate source");
        run_git(&["commit", "-qam", "candidate"]);

        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
if grep -q candidate "$HOMEBOY_LINT_GLOB"; then
  exit 0
fi
echo 'Invalid ESLint measurement: File ignored because outside of base path.' >&2
exit 2
"#,
        );
        let mut args = lint_args();
        args.changed_since = Some("baseline".to_string());
        args.baseline_flags.ratchet = true;
        args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        let result = run_main_lint_workflow(
            &component,
            source.path(),
            args,
            &RunDir::create().expect("run dir"),
        )
        .expect("workflow result");

        assert_eq!((result.status.as_str(), result.exit_code), ("passed", 0));
        assert!(!result.infrastructure_failure);
        assert!(result.baseline_comparison.is_none());
        let provenance = result.baseline_provenance.expect("baseline provenance");
        assert!(!provenance.compared);
        assert_eq!(
            provenance.resolution,
            crate::extension::lint::baseline::LintBaselineResolution::BaselineInvalid
        );
        assert!(provenance
            .base_failure
            .expect("base failure")
            .output_tail
            .contains("Invalid ESLint measurement"));
    });
}

#[test]
fn changed_since_baseline_skips_files_added_by_candidate() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let run_git = |args: &[&str]| homeboy_test_support::git::output(source.path(), args);
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "homeboy@example.com"]);
        run_git(&["config", "user.name", "Homeboy Test"]);
        std::fs::write(source.path().join("legacy.php"), "<?php // base\n").expect("base");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base"]);
        run_git(&["branch", "baseline"]);
        std::fs::write(source.path().join("legacy.php"), "<?php // candidate\n").expect("modified");
        std::fs::write(source.path().join("added.php"), "<?php // added\n").expect("added");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "candidate"]);

        // Like a real linter, fail the measurement when asked to lint a path
        // that does not exist in the checkout.
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
while IFS= read -r file; do
  test -f "$HOMEBOY_COMPONENT_PATH/$file" || { echo "No such file: $file" >&2; exit 2; }
done < "$HOMEBOY_LINT_CHANGED_FILES_FILE"
"#,
        );
        let mut args = lint_args();
        args.changed_since = Some("baseline".to_string());
        args.baseline_flags.ratchet = true;
        args.precomputed_changed_files =
            Some(vec!["legacy.php".to_string(), "added.php".to_string()]);
        let result = run_main_lint_workflow(
            &component,
            source.path(),
            args,
            &RunDir::create().expect("run dir"),
        )
        .expect("workflow result");

        assert_eq!((result.status.as_str(), result.exit_code), ("passed", 0));
        assert!(!result.infrastructure_failure);
        assert!(!result.baseline_comparison.unwrap().drift_increased);
        let provenance = result.baseline_provenance.expect("baseline provenance");
        assert!(provenance.compared);
        assert_eq!(
            provenance.resolution,
            crate::extension::lint::baseline::LintBaselineResolution::GitBase
        );
    });
}

#[test]
fn changed_since_ratchet_reports_improvement_without_rewriting_full_baseline() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let run_git = |args: &[&str]| {
            homeboy_test_support::git::output(source.path(), args);
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "homeboy@example.com"]);
        run_git(&["config", "user.name", "Homeboy Test"]);
        std::fs::write(source.path().join("legacy.php"), "<?php // base\n").expect("base source");
        std::fs::write(source.path().join("untouched.php"), "<?php // debt\n")
            .expect("untouched debt source");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base"]);
        run_git(&["branch", "baseline"]);
        std::fs::write(source.path().join("legacy.php"), "<?php // candidate\n")
            .expect("candidate source");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "candidate"]);

        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
if grep -q candidate "$HOMEBOY_LINT_GLOB"; then
  if grep -q 'candidate new' "$HOMEBOY_LINT_GLOB"; then
    printf '[{"tool":"phpcs","message":"introduced","fingerprint":"introduced","file":"legacy.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
    exit 1
  fi
  printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
  printf '[{"tool":"phpcs","status":"passed","finding_count":0},{"tool":"phpstan","status":"passed","finding_count":0}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
  exit 0
fi
printf '[{"tool":"phpcs","message":"known","fingerprint":"known","file":"legacy.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
exit 1
"#,
        );

        let full = crate::extension::lint::baseline::LintBaselineProvenance::new(
            Vec::new(),
            vec!["phpcs".into(), "phpstan".into()],
            "full",
            None,
            false,
            None,
            None,
        );
        let recorded = ["known", "untouched"].map(|id| {
            homeboy_core::finding::HomeboyFinding::builder("phpcs", id)
                .fingerprint(id)
                .build()
        });
        let config = crate::extension::lint::baseline::save_baseline_for_scope(
            source.path(),
            "fixture",
            &recorded,
            &full,
        )
        .unwrap();
        let original = std::fs::read(&config).unwrap();

        let mut pr_args = lint_args();
        pr_args.changed_since = Some("baseline".to_string());
        pr_args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        pr_args.baseline_flags.ratchet = true;
        let pr_result = run_main_lint_workflow(
            &component,
            source.path(),
            pr_args,
            &RunDir::create().expect("PR run dir"),
        )
        .expect("PR workflow result");

        assert_eq!(pr_result.status, "passed");
        assert_eq!(pr_result.exit_code, 0);
        assert!(pr_result.findings.as_ref().is_some_and(Vec::is_empty));
        let comparison = pr_result.baseline_comparison.unwrap();
        assert!(comparison.new_items.is_empty());
        assert_eq!(comparison.resolved_fingerprints, ["known"]);
        assert_eq!(std::fs::read(config).unwrap(), original);
        let provenance = pr_result
            .baseline_provenance
            .as_ref()
            .expect("scoped baseline provenance");
        assert!(provenance.compared);
        assert!(provenance.base_ref.is_some());
        assert_eq!(provenance.files, vec!["legacy.php"]);
        assert_eq!(provenance.tools, vec!["phpcs", "phpstan"]);
        assert_eq!(provenance.scope, "changed");
        assert!(provenance.baseline_key.starts_with("lint:"));
        assert_ne!(provenance.baseline_key, "lint");

        std::fs::write(source.path().join("legacy.php"), "<?php // candidate new\n")
            .expect("introduced candidate source");
        let mut introduced_args = lint_args();
        introduced_args.changed_since = Some("baseline".to_string());
        introduced_args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        let introduced = run_main_lint_workflow(
            &component,
            source.path(),
            introduced_args,
            &RunDir::create().expect("introduced finding run dir"),
        )
        .expect("introduced finding workflow result");
        assert_eq!(introduced.status, "failed");
        assert_eq!(introduced.exit_code, 1);
        assert!(introduced
            .baseline_comparison
            .is_some_and(|comparison| comparison.new_items.len() == 1));
    });
}

#[test]
fn changed_since_gate_treats_full_scope_stored_baseline_findings_as_known() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let run_git = |args: &[&str]| {
            homeboy_test_support::git::output(source.path(), args);
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "homeboy@example.com"]);
        run_git(&["config", "user.name", "Homeboy Test"]);
        std::fs::write(source.path().join("legacy.php"), "<?php // base\n").expect("base source");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base"]);
        run_git(&["branch", "release-tag"]);
        std::fs::write(source.path().join("legacy.php"), "<?php // candidate\n")
            .expect("candidate source");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "candidate"]);

        // The full-scope baseline records the standing finding under the
        // full-scope key, which a changed-scope run cannot address by key.
        let full = crate::extension::lint::baseline::LintBaselineProvenance::new(
            Vec::new(),
            vec!["phpcs".to_string()],
            "full",
            None,
            false,
            None,
            None,
        );
        let standing = homeboy_core::finding::HomeboyFinding::builder("phpcs", "standing warning")
            .fingerprint("standing")
            .build();
        crate::extension::lint::baseline::save_baseline_for_scope(
            source.path(),
            "fixture",
            &[standing],
            &full,
        )
        .expect("save full-scope baseline");

        // The linter reports the standing finding only on the candidate
        // tree, mirroring a git-base measurement that finds nothing.
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
if grep -q candidate "$HOMEBOY_LINT_GLOB"; then
  printf '[{"tool":"phpcs","message":"standing warning","fingerprint":"standing","file":"legacy.php"},{"tool":"phpcs","message":"introduced","fingerprint":"introduced","file":"legacy.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
  printf '[{"tool":"phpcs","status":"passed","finding_count":2}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
  exit 1
fi
printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
printf '[{"tool":"phpcs","status":"passed","finding_count":0}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
exit 0
"#,
        );
        let mut args = lint_args();
        args.changed_since = Some("release-tag".to_string());
        args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        let result = run_main_lint_workflow(
            &component,
            source.path(),
            args,
            &RunDir::create().expect("run dir"),
        )
        .expect("workflow result");

        let comparison = result.baseline_comparison.expect("baseline comparison");
        let new: Vec<_> = comparison
            .new_items
            .iter()
            .map(|item| item.fingerprint.as_str())
            .collect();
        // Only the genuinely new finding survives; the stored one is known.
        assert_eq!(new, vec!["introduced"]);
        assert!(comparison.drift_increased);
    });
}

#[test]
fn unavailable_changed_since_baseline_does_not_suppress_matching_stored_findings() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '[{"tool":"phpcs","message":"known","fingerprint":"known","file":"legacy.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
exit 1
"#,
        );
        let mut seed_args = lint_args();
        seed_args.changed_since = Some("unreachable-base".to_string());
        seed_args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        seed_args.baseline_flags.ignore_baseline = true;
        let seed = run_main_lint_workflow(
            &component,
            source.path(),
            seed_args,
            &RunDir::create().expect("seed run dir"),
        )
        .expect("seed workflow result");
        let provenance = seed
            .baseline_provenance
            .as_ref()
            .expect("stored baseline provenance");
        crate::extension::lint::baseline::save_baseline_for_scope(
            source.path(),
            "fixture",
            seed.findings.as_deref().expect("seed findings"),
            provenance,
        )
        .expect("save matching baseline");

        let mut args = lint_args();
        args.changed_since = Some("unreachable-base".to_string());
        args.precomputed_changed_files = Some(vec!["legacy.php".to_string()]);
        let result = run_main_lint_workflow(
            &component,
            source.path(),
            args,
            &RunDir::create().expect("candidate run dir"),
        )
        .expect("candidate workflow result");

        assert_eq!(result.status, "failed");
        assert_eq!(result.exit_code, 1);
        assert!(result.baseline_comparison.is_none());
        assert!(result
            .baseline_provenance
            .is_some_and(|provenance| !provenance.compared));
        assert_eq!(result.findings.as_ref().map(Vec::len), Some(1));
    });
}

#[test]
fn runner_failure_without_findings_is_an_infrastructure_error_without_autofix() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
printf '%s\n' 'toolchain unavailable' >&2
exit 127
"#,
        );
        let run_dir = RunDir::create().expect("run dir");

        let workflow =
            run_main_lint_workflow(&component, source.path(), routed_lint_args(), &run_dir)
                .expect("runner failure should normalize into a result");

        assert_eq!(workflow.status, "error");
        assert_eq!(workflow.exit_code, 127);
        assert!(workflow.infrastructure_failure);
        assert!(workflow.findings.as_ref().is_some_and(Vec::is_empty));
        assert_eq!(
            workflow
                .summary
                .as_ref()
                .map(|summary| summary.total_findings),
            Some(0)
        );
        assert!(workflow
            .producer_summaries
            .iter()
            .all(|summary| summary.finding_count == 0));
        assert!(!workflow
            .hints
            .as_ref()
            .is_some_and(|hints| hints.iter().any(|hint| hint.starts_with("Auto-fix:"))));
    });
}

#[test]
fn multi_route_failure_retains_later_success_evidence() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
if [ "$HOMEBOY_STEP" = "php" ]; then
  printf '[{"tool":"phpcs","message":"first route finding","fingerprint":"first","file":"legacy.php"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
  exit 1
fi
printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
exit 0
"#,
        );
        let run_dir = RunDir::create().expect("run dir");

        let workflow =
            run_main_lint_workflow(&component, source.path(), routed_lint_args(), &run_dir)
                .expect("workflow result");

        assert_eq!(workflow.status, "failed");
        assert_eq!(workflow.findings.as_ref().map(Vec::len), Some(1));
        let paths = producer_sidecar_paths(&workflow);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().all(|path| path.is_file()));
    });
}

#[test]
fn successful_zero_finding_routes_initialize_and_clean_evidence() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let component = routed_lint_component(home.path(), source.path(), "#!/bin/sh\nexit 0\n");
        let run_dir = RunDir::create().expect("run dir");

        let workflow =
            run_main_lint_workflow(&component, source.path(), routed_lint_args(), &run_dir)
                .expect("workflow result");

        assert_eq!(workflow.status, "passed");
        let paths = producer_sidecar_paths(&workflow);
        assert_eq!(paths.len(), 2);
        assert!(
            paths[0].is_file(),
            "primary run evidence remains caller-owned"
        );
        assert!(!paths[1].exists(), "successful child route must be cleaned");
    });
}

#[test]
fn nested_component_scope_uses_existing_component_relative_file_paths() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let repo = tempfile::tempdir().expect("repo dir");
        let run_git = |args: &[&str]| {
            homeboy_test_support::git::output(repo.path(), args);
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "homeboy@example.com"]);
        run_git(&["config", "user.name", "Homeboy Test"]);
        let component_path = repo.path().join("packages/fixture");
        std::fs::create_dir_all(&component_path).expect("component dir");
        std::fs::write(component_path.join("initial.php"), "<?php\n").expect("initial source");
        run_git(&["add", "packages/fixture/initial.php"]);
        run_git(&["commit", "-q", "-m", "initial"]);
        run_git(&["tag", "fixture-v1.0.0"]);
        std::fs::write(component_path.join("changed.php"), "<?php echo 1;\n")
            .expect("changed source");
        std::fs::write(repo.path().join("outside.php"), "<?php echo 2;\n").expect("outside source");
        run_git(&["add", "packages/fixture/changed.php", "outside.php"]);
        run_git(&["commit", "-q", "-m", "change nested and outside files"]);

        let component = routed_lint_component(
            home.path(),
            &component_path,
            r#"#!/bin/sh
changed="$(cat "$HOMEBOY_LINT_CHANGED_FILES_FILE")"
test -f "$HOMEBOY_LINT_GLOB" || exit 2
printf '[{"tool":"fixture","message":"%s|%s","fingerprint":"scope","file":"changed.php"}]' "$HOMEBOY_LINT_GLOB" "$changed" > "$HOMEBOY_LINT_FINDINGS_FILE"
exit 1
"#,
        );
        let run_dir = RunDir::create().expect("run dir");
        let mut args = lint_args();
        args.changed_since = Some("fixture-v1.0.0".to_string());
        args.json_summary = true;

        let workflow = run_main_lint_workflow(&component, &component_path, args, &run_dir)
            .expect("workflow result");

        let expected_glob = component_path.join("changed.php");
        assert!(expected_glob.is_file());
        assert_eq!(
            workflow.findings.as_ref().unwrap()[0].message,
            format!("{}|changed.php", expected_glob.display())
        );
        let manifest = run_dir.step_file(homeboy_core::engine::run_dir::files::LINT_CHANGED_FILES);
        assert!(manifest.is_file());
        assert_eq!(std::fs::read_to_string(manifest).unwrap(), "changed.php\n");
        assert!(!workflow.findings.as_ref().unwrap()[0]
            .message
            .contains("packages/fixture/packages/fixture"));
    });
}

#[test]
fn accepted_baseline_does_not_hide_later_route_producer_error() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source dir");
        let mut known = homeboy_core::finding::HomeboyFinding::builder("eslint", "known finding")
            .fingerprint("known")
            .build();
        known.location.file = Some("assets/app.js".to_string());
        let full = crate::extension::lint::baseline::LintBaselineProvenance::new(
            Vec::new(),
            vec!["phpcs".into()],
            "full",
            None,
            false,
            None,
            None,
        );
        crate::extension::lint::baseline::save_baseline_for_scope(
            source.path(),
            "fixture",
            &[known],
            &full,
        )
        .expect("save baseline");
        let component = routed_lint_component(
            home.path(),
            source.path(),
            r#"#!/bin/sh
if [ "$HOMEBOY_STEP" = "php" ]; then
  printf '[]' > "$HOMEBOY_LINT_FINDINGS_FILE"
  exit 0
fi
printf '[{"tool":"eslint","message":"known finding","fingerprint":"known","file":"assets/app.js"}]' > "$HOMEBOY_LINT_FINDINGS_FILE"
printf '[{"tool":"eslint","status":"error","finding_count":1}]' > "$HOMEBOY_LINT_PRODUCERS_FILE"
exit 0
"#,
        );
        let run_dir = RunDir::create().expect("run dir");

        let workflow =
            run_main_lint_workflow(&component, source.path(), routed_lint_args(), &run_dir)
                .expect("workflow result");

        assert_eq!(workflow.status, "failed");
        assert_eq!(workflow.exit_code, 1);
        assert_eq!(workflow.findings.as_ref().map(Vec::len), Some(1));
        assert!(workflow
            .producer_summaries
            .iter()
            .any(|producer| producer.step.as_deref() == Some("js") && producer.status == "error"));
        assert!(workflow.baseline_comparison.is_none());
        assert!(workflow
            .baseline_provenance
            .as_ref()
            .is_some_and(|provenance| !provenance.compared));
    });
}

#[test]
fn scoped_lint_run_dir_disposes_success_and_failure_explicitly() {
    let _guard = homeboy_core::test_support::home_env_guard();
    let root = tempfile::tempdir().expect("runtime root");
    std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", root.path());

    let success = RunDir::create().expect("success run");
    let success_path = success.path().to_path_buf();
    finish_scoped_lint_run_dir(Some(&success), true);
    assert!(!success_path.exists());

    let failure = RunDir::create().expect("failure run");
    let failure_path = failure.path().to_path_buf();
    finish_scoped_lint_run_dir(Some(&failure), false);
    assert!(failure_path.exists());
    std::env::remove_var("HOMEBOY_RUNTIME_TMPDIR");
}

#[test]
fn moved_component_findings_are_inherited_but_new_rules_still_block() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let repo = tempfile::tempdir().unwrap();
        let source = repo.path().join("source");
        let destination = repo.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let component = routed_lint_component(
            home.path(),
            &destination,
            r#"#!/bin/sh
cd "$HOMEBOY_COMPONENT_PATH"
file="$(find . -name '*.php' -type f | head -1 | cut -c3-)"
printf '[{"tool":"phpcs","message":"standing","file":"%s","fingerprint":"%s:1:standing"}]' "$file" "$file" > "$HOMEBOY_LINT_FINDINGS_FILE"
if grep -q introduced "$file"; then
  printf '[{"tool":"phpcs","message":"new rule","file":"%s","fingerprint":"%s:1:new"},{"tool":"phpcs","message":"standing","file":"%s","fingerprint":"%s:1:standing"}]' "$file" "$file" "$file" "$file" > "$HOMEBOY_LINT_FINDINGS_FILE"
fi
exit 1
"#,
        );
        let portable = crate::component::portable_json(&component).unwrap();
        std::fs::write(source.join("homeboy.json"), portable.to_string()).unwrap();
        std::fs::write(source.join("old.php"), "<?php // standing warning\n").unwrap();
        let git = |args: &[&str]| {
            homeboy_test_support::git::output(repo.path(), args);
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["branch", "baseline"]);
        git(&["mv", "source/old.php", "destination/new.php"]);
        git(&["commit", "-qm", "move"]);
        let run = || {
            let mut args = lint_args();
            args.changed_since = Some("baseline".into());
            args.precomputed_changed_files = Some(vec!["destination/new.php".into()]);
            run_main_lint_workflow(&component, &destination, args, &RunDir::create().unwrap())
                .unwrap()
        };
        let moved = run();
        assert_eq!(moved.exit_code, 0);
        assert!(moved.baseline_comparison.unwrap().new_items.is_empty());
        std::fs::write(
            destination.join("new.php"),
            "<?php // standing warning\n// introduced\n",
        )
        .unwrap();
        let changed = run();
        assert_eq!(changed.exit_code, 1, "{changed:?}");
        assert_eq!(changed.baseline_comparison.unwrap().new_items.len(), 1);
    });
}

/// The f448aece shape (#20401): phpcs passed, eslint failed to bootstrap with
/// no findings and the runner exited 2, phpstan reported one finding. Findings
/// stay findings next to the unavailable producer, the base comparison still
/// runs, and only a run without findings is an infrastructure failure.
#[test]
fn unavailable_producer_does_not_relabel_other_producers_findings() {
    use homeboy_extension_contract::PhaseFailureCategory::{Findings, Infrastructure};
    const FILE: &str =
        "includes/integrations/jetpack/class-static-site-importer-jetpack-submission.php";
    homeboy_core::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| homeboy_test_support::git::output(source.path(), args);
        git(&["init", "-q"]);
        git(&["config", "user.email", "homeboy@example.com"]);
        git(&["config", "user.name", "Homeboy Test"]);
        std::fs::create_dir_all(source.path().join("includes/integrations/jetpack")).unwrap();
        std::fs::write(source.path().join(FILE), "<?php // base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["branch", "baseline"]);
        std::fs::write(source.path().join(FILE), "<?php // candidate\n").unwrap();
        git(&["commit", "-qam", "candidate"]);
        let component = routed_lint_component(
            home.path(),
            source.path(),
            &format!(
                r#"#!/bin/sh
echo 'bootstrap failure: ESLint runner not found at /missing/eslint-runner.sh' >&2
phpstan='[]' status=passed count=0
if [ ! -f "$HOMEBOY_COMPONENT_PATH/clean" ]; then
  phpstan='[{{"tool":"phpstan","message":"Cannot call method on mixed.","rule":"phpstan.method.nonObject","fingerprint":"nonobject","file":"{FILE}","line":53}}]' status=failed count=1
fi
printf '%s' "$phpstan" > "$HOMEBOY_LINT_FINDINGS_FILE"
printf '[{{"tool":"phpcs","status":"passed","finding_count":0}},{{"tool":"eslint","status":"failed","finding_count":0}},{{"tool":"phpstan","status":"%s","finding_count":%s}}]' "$status" "$count" > "$HOMEBOY_LINT_PRODUCERS_FILE"
exit 2
"#
            ),
        );
        let mut changed_since = lint_args();
        changed_since.changed_since = Some("baseline".to_string());
        changed_since.precomputed_changed_files = Some(vec![FILE.to_string()]);
        // A run without findings has the runner's own failure record in place
        // of the producer sidecar, so the unavailable producer is the runner.
        for (args, clean, exit, category, summary, unavailable) in [
            (
                lint_args(),
                false,
                1,
                Findings,
                format!("(first: {FILE}:53)"),
                "eslint",
            ),
            (
                changed_since,
                false,
                1,
                Findings,
                "0 new, 1 already on base".into(),
                "eslint",
            ),
            (
                lint_args(),
                true,
                2,
                Infrastructure,
                "failure (exit 2)".into(),
                "homeboy-extension-runner",
            ),
        ] {
            let marker = source.path().join("clean");
            if clean {
                std::fs::write(&marker, "").unwrap();
            }
            let workflow =
                run_main_lint_workflow(&component, source.path(), args, &RunDir::create().unwrap())
                    .unwrap();
            let _ = std::fs::remove_file(&marker);
            let (output, exit_code) = crate::extension::lint::report::from_main_workflow(workflow);
            let failure = output.failure.unwrap();
            assert_eq!((exit_code, failure.category), (exit, category));
            let reason =
                format!("{unavailable} unavailable: bootstrap failure: ESLint runner not found");
            for text in [&output.phase.summary, &failure.summary] {
                assert!(text.contains(&summary), "{text}");
                assert!(text.contains(&reason), "{text}");
            }
        }
    });
}
