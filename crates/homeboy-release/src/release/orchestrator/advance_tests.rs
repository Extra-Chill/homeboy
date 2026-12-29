use super::*;
use homeboy_test_support::git::output as git;

#[derive(Clone, Copy)]
enum Race {
    Rebuild,
    BuildFails,
    GateFails,
    SecondAdvance,
    Supplied,
    Exact,
}

#[test]
fn a_release_rebuilds_its_package_when_the_branch_advances() {
    release_during_advance(Race::Rebuild);
}

#[test]
fn supplied_artifacts_publish_at_their_tag_when_the_branch_advances() {
    release_during_advance(Race::Supplied);
}

#[test]
fn failed_rebuild_gate_and_second_advance_do_not_publish() {
    for race in [Race::BuildFails, Race::GateFails, Race::SecondAdvance] {
        release_during_advance(race);
    }
}

/// The branch is ahead before the release starts and advances again during it.
#[test]
fn an_exact_release_ships_only_its_source_while_the_branch_advances() {
    release_during_advance(Race::Exact);
}

#[test]
fn prepared_exact_releases_keep_their_sha_and_retry_a_taken_version() {
    use crate::release::{run_command_with_workspace, ReleaseCommandInput, ReleasePipelineOptions};

    let _home = homeboy_core::test_support::HomeGuard::new();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = crate::release::forced_rebuild_tests::fixture(root, ".", false);
    let repo = std::path::Path::new(&path);
    let remote = root.join("remote.git");
    let run = |source: Option<&str>| {
        run_command_with_workspace(
            ReleaseCommandInput {
                component_id: "fixture".to_string(),
                path_override: Some(path.clone()),
                skip_checks: true,
                skip_deps_hydration: true,
                pipeline: ReleasePipelineOptions {
                    exact: true,
                    prepare_only: source.is_none(),
                    push_prepared: source.map(str::to_string),
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        )
    };
    git(
        repo,
        &["commit", "--allow-empty", "-m", "fix: first source"],
    );
    let first = git(repo, &["rev-parse", "HEAD"]);
    git(
        repo,
        &["commit", "--allow-empty", "-m", "fix: second source"],
    );
    let second = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["push", "origin", "main"]);

    let prepare = || {
        let (output, exit) = run(None).unwrap();
        assert_eq!(exit, 0, "{output:#?}");
        assert_eq!(output.result.status, "prepared");
        git(repo, &["rev-parse", "HEAD"])
    };
    git(repo, &["checkout", "--detach", &second]);
    let original_candidate = prepare();
    assert_eq!(git(&remote, &["rev-parse", "main"]), second);
    assert_eq!(git(&remote, &["tag", "--list"]), "v1.2.3");
    git(repo, &["tag", "-d", "v1.2.4"]);

    git(repo, &["checkout", "--detach", &first]);
    let winning_candidate = prepare();
    let error = run(Some(&second)).unwrap_err();
    assert!(error.to_string().contains("sole parent"), "{error}");
    git(repo, &["tag", "-f", "v1.2.4", &first]);
    let error = run(Some(&first)).unwrap_err();
    assert!(error.to_string().contains("tag must point"), "{error}");
    assert_eq!(git(&remote, &["rev-parse", "main"]), second);
    assert_eq!(git(&remote, &["tag", "--list"]), "v1.2.3");
    git(repo, &["tag", "-f", "v1.2.4", &winning_candidate]);
    let (output, exit) = run(Some(&first)).unwrap();
    assert_eq!(exit, 0, "{output:#?}");
    let advanced = git(&remote, &["rev-parse", "main"]);
    assert_eq!(
        git(&remote, &["rev-parse", "v1.2.4^{commit}"]),
        winning_candidate
    );
    assert_eq!(
        git(&remote, &["show", "-s", "--format=%P", "main"]),
        format!("{second} {winning_candidate}")
    );

    git(repo, &["checkout", "--detach", &original_candidate]);
    git(repo, &["tag", "-f", "v1.2.4", &original_candidate]);
    let (output, exit) = run(Some(&second)).unwrap();
    assert_eq!(exit, 1, "{output:#?}");
    assert_eq!(
        output.result.run.unwrap().result.steps[0]
            .data
            .as_ref()
            .unwrap()["reason"],
        "release-version-taken"
    );
    assert_eq!(git(&remote, &["rev-parse", "main"]), advanced);

    git(repo, &["checkout", "--detach", &second]);
    git(repo, &["tag", "-d", "v1.2.4"]);
    git(repo, &["fetch", "origin", "--tags"]);
    let replacement = prepare();
    let (output, exit) = run(Some(&second)).unwrap();
    assert_eq!(exit, 0, "{output:#?}");
    assert_eq!(git(&remote, &["rev-parse", "v1.2.5^{commit}"]), replacement);
    assert_eq!(git(&remote, &["rev-parse", "v1.2.5^"]), second);
    assert_eq!(git(&remote, &["show", "main:VERSION"]), "1.2.5");
    let changelog = git(&remote, &["show", "main:CHANGELOG.md"]);
    assert!(changelog.contains("## [1.2.5]") && changelog.contains("## [1.2.4]"));

    git(repo, &["checkout", "--detach", &second]);
    let (output, exit) = run(None).unwrap();
    assert_eq!(exit, 0, "{output:#?}");
    assert_eq!(
        output.result.skipped_reason.as_deref(),
        Some("release-superseded")
    );
    assert_eq!(git(repo, &["rev-parse", "HEAD"]), second);
}

fn release_during_advance(race: Race) {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = crate::release::forced_rebuild_tests::fixture(root, ".", false);
    let repo_path = std::path::PathBuf::from(&path);
    let repo = repo_path.as_path();
    let remote = root.join("remote.git");
    let other = root.join("other");
    let published = root.join("published.zip");
    let gate_log = root.join("gated");
    let publication = root.join("published");
    let gh = root.join("gh");
    homeboy_test_support::write_executable(&gh, r#"#!/bin/sh
set -eu
case "$1 ${2-}" in
  '--version '| 'auth status') exit 0 ;;
  'pr list')
    printf '[{"state":"MERGED","baseRefName":"main","headRefName":"release/v1.2.4","isCrossRepository":false,"mergeCommit":{"oid":"%s"}}]\n' "$(git rev-parse HEAD)" ;;
  'release create')
    for arg do case "$arg" in */fixture.zip) cp "$arg" "$ASSET" ;; esac; done
    test -f "$ASSET" ;;
  'release view')
    test -f "$ASSET" || exit 1
    echo 'https://api.github.com/repos/example/fixture/releases/1' ;;
  'api https://api.github.com/repos/example/fixture/releases/1')
    digest=$(sha256sum "$ASSET"); digest=${digest%% *}
    printf '{"tag_name":"v1.2.4","draft":true,"assets":[{"name":"fixture.zip","size":%s,"state":"uploaded","digest":"sha256:%s"}]}\n' "$(wc -c < "$ASSET")" "$digest" ;;
  'release edit') touch "$PUBLISHED" ;;
  *) echo 'HTTP 404' >&2; exit 1 ;;
esac
"#, 0o755).unwrap();
    let config_path = repo.join("homeboy.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["remote_url"] = "https://github.com/example/fixture.git".into();
    config["github"] = serde_json::json!({"hosts":{"github.com":{"env":{
        "PATH": format!("{}:/usr/bin:/bin:/sbin", root.display()),
        "ASSET": published,
        "PUBLISHED": publication,
    }}}});
    config["scripts"] = serde_json::json!({"build":["sh build.sh"]});
    config["build_artifact"] = "build/fixture.zip".into();
    config["release"] =
        serde_json::json!({"gates":[{"id":"inspect","run":"sh gate.sh {artifact}"}]});
    std::fs::write(config_path, config.to_string()).unwrap();
    let build_failure = if matches!(race, Race::BuildFails) {
        "test ! -f advance.txt"
    } else {
        ":"
    };
    std::fs::write(repo.join("build.sh"), format!("set -eu\n{build_failure}\nmkdir -p build\ngit archive --format=zip HEAD > build/fixture.zip\n")).unwrap();
    let exact = matches!(race, Race::Exact);
    let on_second_gate = match race {
        Race::SecondAdvance => format!("git -C '{}' push origin HEAD:main", other.display()),
        Race::GateFails => "exit 9".into(),
        _ => ":".into(),
    };
    std::fs::write(
        repo.join("gate.sh"),
        format!(
            r#"set -eu
if git cat-file -e HEAD:advance.txt 2>/dev/null; then
    unzip -p "$1" advance.txt | grep -qx 'new content'
    echo rebuilt >> '{gate}'
    {on_second_gate}
else
    if unzip -Z1 "$1" | grep -qx advance.txt; then exit 1; fi
    echo original >> '{gate}'
    git -C '{other}' push origin {advance}:main
fi
"#,
            gate = gate_log.display(),
            other = other.display(),
            advance = if exact { "HEAD" } else { "HEAD~" }
        ),
    )
    .unwrap();
    let supplied = matches!(race, Race::Supplied);
    if supplied {
        std::fs::write(repo.join("VERSION"), "1.2.4\n").unwrap();
    }
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "fix: add package fixture"]);
    git(repo, &["push", "origin", "main"]);
    let original = git(repo, &["rev-parse", "HEAD"]);
    git(
        root,
        &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
    );
    git(&other, &["config", "user.name", "Fixture"]);
    git(&other, &["config", "user.email", "fixture@example.test"]);
    std::fs::write(other.join("advance.txt"), "new content\n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-m", "fix: include new file"]);
    let first = git(&other, &["rev-parse", "HEAD"]);
    git(
        &other,
        &["commit", "--allow-empty", "-m", "fix: second advance"],
    );
    let second = git(&other, &["rev-parse", "HEAD"]);
    if exact {
        git(&other, &["push", "origin", "HEAD~:main"]);
        git(repo, &["fetch", "origin"]);
    }

    let roots = homeboy_core::paths::PathRoots::new(
        root.join("config"),
        root.join("data"),
        root.join("artifacts"),
    );
    let mut options = ReleaseOptions {
        path_override: Some(path),
        bump_type: "patch".into(),
        skip_checks: true,
        skip_deps_hydration: true,
        skip_build_validation: true,
        ..Default::default()
    };
    options.bump_policy.bump_type_explicit = true;
    options.pipeline.exact = exact;
    if supplied {
        let dir = root.join("supplied");
        std::fs::create_dir(&dir).unwrap();
        git(
            repo,
            &[
                "archive",
                "--format=zip",
                "-o",
                dir.join("fixture.zip").to_str().unwrap(),
                "HEAD",
            ],
        );
        crate::release::write_artifact_source_authority_manifest(
            &dir, "fixture", "v1.2.4", "1.2.4", &original, None,
        )
        .unwrap();
        options.pipeline.head = true;
        options.pipeline.from_artifacts = Some(dir.display().to_string());
    }
    let (_, run, _) = run_with_plan(&roots, "fixture", &options).unwrap();
    let branch = git(&remote, &["rev-parse", "main"]);
    if supplied {
        // The tag names the commit the supplied bytes were built from, so later
        // commits on the branch do not concern this release.
        assert_eq!(run.result.status, ReleaseStepStatus::Success, "{run:#?}");
        assert!(publication.exists());
        let archive = zip::ZipArchive::new(std::fs::File::open(published).unwrap()).unwrap();
        assert!(!archive.file_names().any(|name| name == "advance.txt"));
        assert_eq!(std::fs::read_to_string(gate_log).unwrap(), "original\n");
        assert_eq!(git(&remote, &["rev-parse", "v1.2.4^{commit}"]), original);
        assert_eq!(branch, first);
    } else if exact {
        assert_eq!(run.result.status, ReleaseStepStatus::Success, "{run:#?}");
        assert!(publication.exists());
        let archive = zip::ZipArchive::new(std::fs::File::open(published).unwrap()).unwrap();
        assert!(!archive.file_names().any(|name| name == "advance.txt"));
        assert_eq!(std::fs::read_to_string(gate_log).unwrap(), "original\n");
        // The tag is the version commit on the source; the branch merges it.
        let tagged = git(&remote, &["rev-parse", "v1.2.4^{commit}"]);
        assert_eq!(git(&remote, &["rev-parse", "v1.2.4^"]), original);
        assert_eq!(
            git(&remote, &["show", "-s", "--format=%P", "main"]),
            format!("{second} {tagged}")
        );
        assert_eq!(git(&remote, &["show", "main:VERSION"]), "1.2.4");
        // The commits it left out are what the next release starts from.
        assert_eq!(
            git(
                &remote,
                &["log", "--no-merges", "--format=%s", "v1.2.4..main"]
            ),
            "fix: second advance\nfix: include new file"
        );
        // Releasing the same source again defers to the release that covers it.
        git(repo, &["checkout", "--detach", &original]);
        let (plan, _, _) = run_with_plan(&roots, "fixture", &options).unwrap();
        assert_eq!(
            plan.plan.steps[0].inputs["reason"], "release-superseded",
            "{plan:#?}"
        );
    } else if matches!(race, Race::Rebuild) {
        assert_eq!(run.result.status, ReleaseStepStatus::Success, "{run:#?}");
        assert!(publication.exists());
        let mut archive = zip::ZipArchive::new(std::fs::File::open(published).unwrap()).unwrap();
        let mut contents = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("advance.txt").unwrap(), &mut contents)
            .unwrap();
        assert_eq!(contents, "new content\n");
        assert_eq!(
            std::fs::read_to_string(gate_log).unwrap(),
            "original\nrebuilt\n"
        );
        assert_eq!(git(&remote, &["rev-parse", "v1.2.4^{commit}"]), branch);
        for (id, key) in [("package", "build_commit"), ("git.tag", "head")] {
            let data = run
                .result
                .steps
                .iter()
                .find(|step| step.id == id)
                .unwrap()
                .data
                .as_ref()
                .unwrap();
            assert_eq!(data[key].as_str(), Some(branch.as_str()));
        }
        assert!(run
            .result
            .warnings
            .iter()
            .any(|warning| warning.contains("Concurrent advance on origin/main")));
    } else {
        let failed = run.result.steps.last().unwrap();
        assert_eq!(failed.status, ReleaseStepStatus::Failed, "{run:#?}");
        assert_eq!(failed.id, "git.push");
        assert_eq!(
            branch,
            if matches!(race, Race::SecondAdvance) {
                second
            } else {
                first
            }
        );
        assert_eq!(git(&remote, &["tag", "--list"]), "v1.2.3");
        assert_eq!(git(repo, &["tag", "--list"]), "v1.2.3");
        assert_eq!(git(repo, &["rev-parse", "HEAD"]), original);
        assert!(!published.exists());
        assert_eq!(run.result.rollback.unwrap().status, "restored");
    }
}
