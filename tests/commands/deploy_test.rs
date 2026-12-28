use super::{run_deploy as run, DeployArgs};
use crate::cli_surface::{Cli, Commands};
use clap::Parser;
use std::collections::BTreeMap;

/// Every dangerous source mode refuses a real deploy without
/// `--confirm-dangerous`, and names itself in the refusal.
#[test]
fn dangerous_real_deploys_require_explicit_confirmation() {
    let manifest = tempfile::NamedTempFile::new().expect("manifest file");
    std::fs::write(
        manifest.path(),
        r#"{"schema":"homeboy/release-set/v1","components":[{"id":"fixture","ref":"accepted"}]}"#,
    )
    .expect("manifest");
    let manifest_path = manifest.path().display().to_string();

    let cases: [(&str, Box<dyn Fn(&mut DeployArgs)>); 4] = [
        ("--head", Box::new(|args| args.head = true)),
        ("--force", Box::new(|args| args.force = true)),
        (
            "--ref",
            Box::new(|args| args.requested_ref = Some("accepted-commit".to_string())),
        ),
        (
            "--release-set",
            Box::new(move |args| args.release_set = Some(manifest_path.clone())),
        ),
    ];
    for (flag, customize) in cases {
        let error = match run(deploy_args(|args| {
            args.target_id = Some("project-a".to_string());
            args.component_ids = vec!["component-a".to_string()];
            customize(args);
        })) {
            Ok(_) => panic!("{flag} real deploy should require --confirm-dangerous"),
            Err(error) => error,
        };
        assert!(
            error
                .message
                .contains(&format!("{flag} require explicit --confirm-dangerous")),
            "{flag}: {}",
            error.message
        );
    }
}

#[test]
fn deploy_head_dry_run_does_not_require_dangerous_confirmation() {
    let result = run(deploy_args(|args| {
        args.target_id = Some("missing-project".to_string());
        args.component_ids = vec!["component-a".to_string()];
        args.head = true;
        args.dry_run = true;
    }));

    let err = match result {
        Ok(_) => panic!(
            "dry-run should pass the dangerous-mode confirmation boundary before project lookup"
        ),
        Err(err) => err,
    };
    assert!(!err
        .message
        .contains("requires explicit --confirm-dangerous"));
}

#[test]
fn release_set_check_is_rejected_before_ref_resolution_or_materialization() {
    let result = run(deploy_args(|args| {
        args.release_set = Some("not-read.json".to_string());
        args.check = true;
    }));
    let error = match result {
        Ok(_) => panic!(
            "release-set check must be rejected before it reads or mutates a source checkout"
        ),
        Err(error) => error,
    };

    assert!(error
        .message
        .contains("--check cannot be combined with --release-set"));
}

/// A declared-empty release set is a clean no-op: it never loads the project
/// (here, one that does not exist) or touches a remote.
#[test]
fn empty_release_set_deploy_is_a_clean_no_op() {
    let manifest = tempfile::NamedTempFile::new().expect("manifest file");
    std::fs::write(
        manifest.path(),
        r#"{"schema":"homeboy/release-set/v1","components":[]}"#,
    )
    .expect("manifest");

    let (output, exit_code) = run(deploy_args(|args| {
        args.project = Some("missing-project".to_string());
        args.release_set = Some(manifest.path().display().to_string());
        args.confirm_dangerous = true;
    }))
    .expect("an empty release set deploys nothing and succeeds");

    assert_eq!(exit_code, 0);
    assert!(output.results.is_empty());
    assert_eq!(output.summary.failed, 0);
    assert!(output.release_set_identity.is_some());
}

/// `--emit-release-set` only pins an `--outdated --dry-run` plan.
#[test]
fn emit_release_set_requires_an_outdated_dry_run() {
    for argv in [
        vec![
            "homeboy",
            "deploy",
            "site",
            "--outdated",
            "--emit-release-set",
            "set.json",
        ],
        vec![
            "homeboy",
            "deploy",
            "site",
            "--dry-run",
            "--emit-release-set",
            "set.json",
        ],
    ] {
        assert!(Cli::try_parse_from(&argv).is_err(), "{argv:?}");
    }
    let cli = Cli::try_parse_from([
        "homeboy",
        "deploy",
        "site",
        "--outdated",
        "--dry-run",
        "--emit-release-set",
        "set.json",
    ])
    .expect("outdated dry-run may emit a release set");
    let Commands::Deploy(args) = cli.command else {
        panic!("expected deploy command");
    };
    assert_eq!(args.emit_release_set.as_deref(), Some("set.json"));
}

#[test]
fn package_only_requires_an_exact_ref_outdated_dry_run() {
    let base = ["homeboy", "deploy", "site", "--package-only"];
    let required = ["--dry-run", "--outdated", "--ref", "fixture-sha"];
    for (missing, flags) in [
        ("--dry-run", &required[1..]),
        ("--outdated", &["--dry-run", "--ref", "fixture-sha"][..]),
        ("--ref", &required[..2]),
    ] {
        let Err(error) = Cli::try_parse_from(base.into_iter().chain(flags.iter().copied())) else {
            panic!("accepted package-only without {missing}");
        };
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(error.to_string().contains(missing), "{error}");
    }
    for conflict in [&["--check"][..], &["--emit-release-set", "set.json"]] {
        let Err(error) = Cli::try_parse_from(
            base.into_iter()
                .chain(required)
                .chain(conflict.iter().copied()),
        ) else {
            panic!("accepted package-only with {conflict:?}");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(error.to_string().contains(conflict[0]), "{error}");
    }
}

#[test]
fn package_only_preview_exports_packages_for_an_empty_target() {
    with_empty_target_preview(true, |output, exit_code, sha| {
        assert_eq!(exit_code, 0);
        for row in output["results"].as_array().unwrap() {
            assert_eq!(row["status"], "planned", "{row:?}");
            assert_eq!(row["resolved_sha"], sha);
            let exported =
                std::path::Path::new(row["artifact_path"].as_str().expect("package path"));
            assert!(exported.is_absolute() && exported.is_file());
            assert!(row["content_key"]
                .as_str()
                .is_some_and(|key| !key.is_empty()));
            assert_eq!(
                row["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter(|warning| warning.contains("install route was not checked"))
                    .count(),
                1
            );
        }
    });
}

#[test]
fn a_dry_run_without_package_only_still_fails_the_layout_precondition() {
    with_empty_target_preview(false, |output, exit_code, _| {
        assert_ne!(exit_code, 0);
        assert_eq!(output["summary"]["failed"], 2);
        for row in output["results"].as_array().unwrap() {
            assert_eq!(row["status"], "failed", "{row:?}");
            let error = row["error"].as_str().expect("layout error");
            assert!(
                error.contains("release layout precondition failed"),
                "{error}"
            );
            assert!(error.contains("target parent missing"), "{error}");
        }
    });
}

fn with_empty_target_preview(package_only: bool, check: impl FnOnce(serde_json::Value, i32, &str)) {
    use homeboy_core::{project, server};
    use homeboy_test_support::git::{output, run as git};
    use serde_json::json;
    use std::fs;

    crate::test_support::with_isolated_home(|home| {
        let root = home.path();
        let _cache = homeboy_core::test_support::EnvVarGuard::set(
            "HOMEBOY_BUILD_CACHE_DIR",
            root.join("package-cache"),
        );
        let target = root.join("empty-target");
        fs::create_dir(&target).unwrap();
        let plugins = target.join("plugins");
        let precondition_marker = root.join("precondition-ran");
        let probe_marker = root.join("probe-ran");
        let quote = |path: &std::path::Path| {
            homeboy_core::error::posix_quote_arg(&path.display().to_string())
        };
        let extension = root.join(".config/homeboy/extensions/preview-packager");
        fs::create_dir_all(&extension).unwrap();
        fs::write(extension.join("preview-packager.json"), json!({
            "name": "preview-packager",
            "version": "1.0.0",
            "build": {"extension_script": "build.sh", "artifact_pattern": "build/plugin.zip"},
            "deploy": {"archive_install": [{
                "path_pattern": format!("{}/", plugins.display()),
                "staging_path": root.join("uploads"),
                "direct_install_probe_command": format!("touch {}; exit 1", quote(&probe_marker)),
                "release_layout": {"precondition_command": format!(
                    "touch {}; test -d \"$parent\" || {{ echo 'target parent missing'; exit 1; }}",
                    quote(&precondition_marker)
                )}
            }]}
        }).to_string()).unwrap();
        fs::write(
            extension.join(".source-requested-ref"),
            format!("v{}", homeboy_product_identity::product_version()),
        )
        .unwrap();
        fs::write(
            extension.join("build.sh"),
            "mkdir -p build\ngit archive --format=zip --output=build/plugin.zip HEAD plugin.php\n",
        )
        .unwrap();

        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        let components = ["alpha", "beta"].map(|id| {
            let source = repo.join(id);
            fs::create_dir(&source).unwrap();
            fs::write(source.join("plugin.php"), format!("Version: 2.0.0\n{id}\n")).unwrap();
            fs::write(
                source.join("homeboy.json"),
                json!({
                    "id": id,
                    "remote_path": format!("plugins/{id}"),
                    "extensions": {"preview-packager": {}},
                    "extract_command": "unzip -o {{artifact}}",
                    "version_targets": [{"file": "plugin.php", "pattern": "Version: ([0-9.]+)"}]
                })
                .to_string(),
            )
            .unwrap();
            project::ProjectComponentAttachment {
                id: id.into(),
                local_path: source.display().to_string(),
                ..Default::default()
            }
        });
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "requested packages"]);
        let sha = output(&repo, &["rev-parse", "HEAD"]);
        let mut local: server::Server =
            serde_json::from_value(json!({"host": "127.0.0.1", "user": "test"})).unwrap();
        local.id = "local".into();
        server::save(&local).unwrap();
        project::save(&project::Project {
            id: "site".into(),
            server_id: Some("local".into()),
            base_path: Some(target.display().to_string()),
            components: components.into(),
            ..Default::default()
        })
        .unwrap();

        let mut argv = vec![
            "homeboy",
            "deploy",
            "site",
            "--ref",
            &sha,
            "--outdated",
            "--dry-run",
        ];
        if package_only {
            argv.push("--package-only");
        }
        let Commands::Deploy(args) = Cli::try_parse_from(argv).expect("parse preview").command
        else {
            panic!("expected deploy command");
        };
        let (result, exit_code) = run(args).expect("run preview");
        assert_eq!(result.results.len(), 2, "{:?}", result.results);
        assert_eq!(precondition_marker.exists(), !package_only);
        assert_eq!(probe_marker.exists(), !package_only);
        assert!(target.read_dir().unwrap().next().is_none());
        check(serde_json::to_value(result).unwrap(), exit_code, &sha);
    });
}

fn deploy_args(mut customize: impl FnMut(&mut DeployArgs)) -> DeployArgs {
    let mut args = DeployArgs {
        command: None,
        target_id: None,
        component_ids: Vec::new(),
        project: None,
        component: None,
        json: None,
        all: false,
        outdated: false,
        behind_upstream: false,
        dry_run: false,
        package_only: false,
        confirm_dangerous: false,
        check: false,
        verify: false,
        force: false,
        keep_deps: false,
        version: None,
        no_pull: false,
        allow_stale_source: false,
        allow_downgrade: false,
        head: false,
        release_set: None,
        emit_release_set: None,
        requested_ref: None,
        tagged: false,
        target: None,
        exact_refs: BTreeMap::new(),
        resolved_refs: BTreeMap::new(),
        preflighted_source_paths: BTreeMap::new(),
        preflighted_component_identities: BTreeMap::new(),
        pinned_release_assets: BTreeMap::new(),
    };
    customize(&mut args);
    args
}

/// A tag-style `--version v1.2.3` names the same release as `1.2.3` (#14413).
#[test]
fn version_accepts_a_tag_style_v_prefix() {
    for (input, expected) in [
        ("v0.39.0", "0.39.0"),
        ("0.39.0", "0.39.0"),
        ("vnext", "vnext"),
    ] {
        let cli = Cli::try_parse_from(["homeboy", "deploy", "site", "plugin", "--version", input])
            .expect("deploy --version parses");
        let Commands::Deploy(args) = cli.command else {
            panic!("expected deploy command");
        };
        assert_eq!(args.version.as_deref(), Some(expected));
    }
}

/// `--ref` selects immutable source; `--version` asserts what that source
/// builds. Recovery needs both at once (#10648).
#[test]
fn exact_ref_deploy_accepts_an_independent_expected_version() {
    let cli = Cli::try_parse_from([
        "homeboy",
        "deploy",
        "--project",
        "project-a",
        "--component",
        "component-a",
        "--ref",
        "v0.170.8",
        "--version",
        "0.170.8",
    ])
    .expect("--ref and --version answer different questions and must combine");

    let Commands::Deploy(args) = cli.command else {
        panic!("expected deploy command");
    };
    assert_eq!(args.requested_ref.as_deref(), Some("v0.170.8"));
    assert_eq!(args.version.as_deref(), Some("0.170.8"));
}
