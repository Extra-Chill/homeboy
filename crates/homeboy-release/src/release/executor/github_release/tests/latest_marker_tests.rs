//! Which release keeps GitHub's Latest marker when releases publish out of order.
#![cfg(unix)]

use homeboy_core::component::GithubHostConfig;

use super::super::run_github_release;
use super::{component_for_repo, git_repo, test_repo};
use crate::release::types::ReleaseState;

/// What the fake `gh` answers for `releases/latest`.
#[derive(Clone, Copy)]
enum Latest {
    Tag(&'static str),
    Fails(&'static str),
}

/// Publish an existing draft of `tag` through the `github.release` step and
/// return the Latest flag it passed. The publish command fails, so the same run
/// also proves that the printed recovery command carries the same flag.
fn published_latest_flag(
    tag: &str,
    component_dir: &str,
    release_latest: Option<bool>,
    latest: Latest,
) -> Option<String> {
    let checkout = git_repo();
    let local_path = checkout.path().join(component_dir);
    std::fs::create_dir_all(&local_path).unwrap();
    let bin = tempfile::tempdir().unwrap();
    let publish_log = bin.path().join("publish.log");
    let latest = match latest {
        Latest::Tag(tag) => format!("echo '{tag}'"),
        Latest::Fails(stderr) => format!("echo '{stderr}' >&2; exit 1"),
    };
    homeboy_test_support::write_executable(
        bin.path().join("gh"),
        format!(
            r#"#!/bin/sh
case "$*" in
  "api repos/example-org/studio-web/releases/latest "*) {latest} ;;
  "api repos/example-org/studio-web/releases/tags/{tag}")
    echo '{{"tag_name":"{tag}","draft":true,"assets":[]}}' ;;
  "release edit "*) echo "$*" >> '{}'; echo 'HTTP 502' >&2; exit 1 ;;
esac
"#,
            publish_log.display()
        ),
        0o755,
    )
    .unwrap();

    let github = test_repo();
    let mut component = component_for_repo(&local_path);
    component.remote_url = Some(format!(
        "https://{}/{}/{}",
        github.host, github.owner, github.repo
    ));
    component.github.release_latest = release_latest;
    component.github.hosts.insert(
        github.host,
        GithubHostConfig {
            env: [("PATH".into(), bin.path().display().to_string())].into(),
            ..GithubHostConfig::default()
        },
    );
    let state = ReleaseState {
        tag: Some(tag.to_string()),
        ..ReleaseState::default()
    };

    let result = run_github_release(&component, &state, false).expect("release step");

    let published = std::fs::read_to_string(&publish_log).expect("the draft must be published");
    let published = published.trim();
    let data = result.data.expect("step data");
    let recovery = data["repair"]["publish_command"]
        .as_str()
        .expect("recovery command");
    assert!(
        recovery.ends_with(&format!("gh {published}")),
        "recovery `{recovery}` differs from publication `{published}`"
    );
    published
        .split(' ')
        .find(|arg| arg.starts_with("--latest"))
        .map(str::to_string)
}

#[test]
fn an_older_release_does_not_take_latest() {
    // The second pair orders the other way round when compared as text.
    for (tag, latest) in [("v0.565.7", "v0.565.8"), ("v0.565.9", "v0.565.10")] {
        for release_latest in [None, Some(true)] {
            assert_eq!(
                published_latest_flag(tag, "", release_latest, Latest::Tag(latest)).as_deref(),
                Some("--latest=false"),
                "{tag} after {latest}, release_latest {release_latest:?}"
            );
        }
    }
    assert_eq!(
        published_latest_flag(
            "test-component-v1.2.3",
            "packages/test-component",
            None,
            Latest::Tag("test-component-v1.3.0"),
        )
        .as_deref(),
        Some("--latest=false")
    );
}

#[test]
fn other_releases_keep_the_configured_latest_flag() {
    let cases = [
        ("newer version", "", Latest::Tag("v0.565.9")),
        ("same version", "", Latest::Tag("v0.565.10")),
        ("another tag prefix", "", Latest::Tag("other-v9.0.0")),
        (
            "root release, scoped component",
            "packages/test-component",
            Latest::Tag("v9.0.0"),
        ),
        (
            "no latest release",
            "",
            Latest::Fails("gh: Not Found (HTTP 404)"),
        ),
        (
            "unreadable",
            "",
            Latest::Fails("gh: Bad Gateway (HTTP 502)"),
        ),
    ];
    for (case, component_dir, latest) in cases {
        let tag = if component_dir.is_empty() {
            "v0.565.10"
        } else {
            "test-component-v0.565.10"
        };
        for (release_latest, expected) in [
            (None, None),
            (Some(true), Some("--latest")),
            (Some(false), Some("--latest=false")),
        ] {
            assert_eq!(
                published_latest_flag(tag, component_dir, release_latest, latest).as_deref(),
                expected,
                "{case}, release_latest {release_latest:?}"
            );
        }
    }
}
