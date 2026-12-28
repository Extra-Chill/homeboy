use super::dependency_graph::stack_outdated_for_component;
use super::stack_refresh::{stack_refresh_for_component, DependencyStackEdgeRefreshState};
use super::stack_source::TEST_BASE;
use crate::component::Component;
use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

fn fixture(responses: Vec<(&str, &str)>) -> std::thread::JoinHandle<Vec<String>> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    TEST_BASE.with(|base| {
        *base.borrow_mut() = Some(format!("http://{}", listener.local_addr().unwrap()))
    });
    let responses: Vec<_> = responses
        .into_iter()
        .map(|(status, body)| (status.to_owned(), body.to_owned()))
        .collect();
    std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "expected another HTTP request");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("HTTP fixture could not accept connection: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut request = String::new();
            BufReader::new(&mut stream).read_line(&mut request).unwrap();
            requests.push(request.split_whitespace().nth(1).unwrap().to_owned());
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    })
}

#[test]
fn http_errors_surface_status_and_github_message() {
    for (url, status, body, expected) in [
        (
            "https://api.github.com/repos/org/tool/releases",
            "403 Forbidden",
            r#"{"message":"API rate limit exceeded"}"#,
            "HTTP 403: API rate limit exceeded",
        ),
        (
            "https://api.github.com/repos/org/tool/releases",
            "502 Bad Gateway",
            "not JSON",
            "HTTP 502: Bad Gateway",
        ),
        (
            "https://registry.npmjs.org/tool",
            "404 Not Found",
            r#"{"message":"not GitHub"}"#,
            "HTTP 404: Not Found",
        ),
    ] {
        let server = fixture(vec![(status, body)]);
        let error = super::stack_source::http_json(url).unwrap_err();
        assert!(error.message.contains(expected), "{}", error.message);
        server.join().unwrap();
    }
    TEST_BASE.with(|base| *base.borrow_mut() = None);
}

fn consumer(path: &std::path::Path, source: serde_json::Value, policy: bool) -> Component {
    let mut component = Component::new(
        "consumer".into(),
        path.display().to_string(),
        String::new(),
        None,
    );
    let mut edge = serde_json::json!({
        "upstream":"tool", "downstream":"consumer", "package":"tool",
        "source":source, "lock":{"kind":"version-file", "path":"pin"},
        "update":"exit 99", "rebuild":true, "post_update":["exit 99"]
    });
    if policy {
        edge["policy"] = serde_json::json!({"max":"same-major"});
    }
    component.dependency_stack = vec![serde_json::from_value(edge).unwrap()];
    component
}

#[test]
fn version_file_github_refresh_inspects_commits_and_skips_all_commands() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pin"), " 1.2.0 \n").unwrap();
    let component = consumer(
        dir.path(),
        serde_json::json!({"github_release":"org/tool"}),
        false,
    );
    let server = fixture(vec![
        (
            "200 OK",
            r#"[{"tag_name":"v1.2.1","draft":false,"prerelease":false},{"tag_name":"v9.0.0","draft":true,"prerelease":false},{"tag_name":"v8.0.0-beta.1","draft":false,"prerelease":true},{"tag_name":"tool-v7.0.0","draft":false,"prerelease":false}]"#,
        ),
        (
            "200 OK",
            r#"{"total_commits":1,"commits":[{"commit":{"message":"fix!: remove old RPC"}}]}"#,
        ),
    ]);
    let result = stack_refresh_for_component(&component, dir.path(), false, true).unwrap();
    server.join().unwrap();
    assert_eq!(result.updated_count, 1);
    assert_eq!(result.edges[0].breaking, Some(true));
    assert!(result.edges[0].command_results.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pin")).unwrap(),
        "1.2.1\n"
    );
}

#[test]
fn github_release_resolution_stops_at_githubs_1000_release_window() {
    // A repo with more than 1000 releases: GitHub returns ten full pages and
    // then 422 for page 11. The fixture serves exactly ten pages, so any
    // eleventh request fails to connect and the edge turns unresolvable.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pin"), "1.0.0\n").unwrap();
    let component = consumer(
        dir.path(),
        serde_json::json!({"github_release":"org/tool"}),
        false,
    );
    let pages: Vec<(&'static str, &'static str)> = (0..10)
        .map(|page| {
            let releases: Vec<String> = (0..100)
                .map(|index| {
                    let patch = 1000 - (page * 100 + index);
                    format!(r#"{{"tag_name":"v1.0.{patch}","draft":false,"prerelease":false}}"#)
                })
                .collect();
            let body: &'static str =
                Box::leak(format!("[{}]", releases.join(",")).into_boxed_str());
            ("200 OK", body)
        })
        .collect();
    let server = fixture(pages);
    let result = stack_outdated_for_component(&component, dir.path()).unwrap();
    server.join().unwrap();
    let edge = serde_json::to_value(&result.edges[0]).unwrap();
    assert_eq!(edge["state"], "behind", "{edge}");
    assert_eq!(edge["newest_version"], "1.0.1000");
}

#[test]
fn version_file_npm_refresh_and_dry_run() {
    for dry_run in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pin"), "0.9.3\n").unwrap();
        let component = consumer(dir.path(), serde_json::json!({"npm":"@org/tool"}), true);
        let server = fixture(vec![("200 OK", r#"{"dist-tags":{"latest":"0.9.4"}}"#)]);
        let result = stack_refresh_for_component(&component, dir.path(), dry_run, true).unwrap();
        server.join().unwrap();
        assert_eq!(result.updated_count, 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("pin")).unwrap(),
            if dry_run { "0.9.3\n" } else { "0.9.4\n" }
        );
        assert!(result.edges[0].command_results.is_empty());
    }
}

#[test]
fn in_release_refresh_skips_unknown_npm_range_without_changing_pin() {
    let dir = tempfile::tempdir().unwrap();
    let pin = dir.path().join("pin");
    std::fs::write(&pin, "1.0.0\n").unwrap();
    let component = consumer(dir.path(), serde_json::json!({"npm":"@org/tool"}), false);
    let server = fixture(vec![("200 OK", r#"{"dist-tags":{"latest":"1.0.1"}}"#)]);
    let result = super::stack_refresh::stack_refresh_nonbreaking_for_component(
        &component,
        dir.path(),
        false,
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(result.exit_code(), 0);
    assert_eq!(result.updated_count, 0);
    let edge = &result.edges[0];
    assert_eq!(
        edge.state,
        DependencyStackEdgeRefreshState::SkippedUnsafeRange
    );
    assert_eq!(edge.breaking, None);
    assert_eq!(
        edge.breaking_reasons,
        ["npm source does not declare an inspectable commit range"]
    );
    assert_eq!(std::fs::read_to_string(&pin).unwrap(), "1.0.0\n");

    // The standalone command still applies the bump and reports an unsafe range.
    let server = fixture(vec![("200 OK", r#"{"dist-tags":{"latest":"1.0.1"}}"#)]);
    let result = stack_refresh_for_component(&component, dir.path(), false, true).unwrap();
    server.join().unwrap();
    assert!(result.breaking);
    assert_eq!(result.updated_count, 1);
    assert_eq!(std::fs::read_to_string(pin).unwrap(), "1.0.1\n");
}

#[test]
fn breaking_only_policy_does_not_hold_majors_and_npm_ignores_it() {
    for (from, latest, breaking) in [
        ("0.9.3", "0.10.0", Some(true)),
        ("1.0.0", "2.0.0", Some(true)),
        ("1.0.0", "1.0.1", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pin"), from).unwrap();
        let mut component = consumer(dir.path(), serde_json::json!({"npm":"@org/tool"}), false);
        component.dependency_stack[0].policy =
            Some(serde_json::from_value(serde_json::json!({"breaking":"commit-markers"})).unwrap());
        let body: &'static str =
            Box::leak(format!(r#"{{"dist-tags":{{"latest":"{latest}"}}}}"#).into_boxed_str());
        let server = fixture(vec![("200 OK", body)]);
        let result = stack_refresh_for_component(&component, dir.path(), true, true).unwrap();
        server.join().unwrap();
        assert_eq!(result.updated_count, 1);
        assert_eq!(result.edges[0].breaking, breaking);
    }
}

#[test]
fn version_file_same_major_is_held_and_untouched() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pin"), "0.9.3\n").unwrap();
    let component = consumer(dir.path(), serde_json::json!({"npm":"@org/tool"}), true);
    for refresh in [false, true] {
        let server = fixture(vec![(
            "200 OK",
            r#"{"dist-tags":{"latest":"1.0.0"},"versions":{"0.9.4":{},"1.0.0":{}}}"#,
        )]);
        if refresh {
            let result = stack_refresh_for_component(&component, dir.path(), false, true).unwrap();
            assert_eq!(result.exit_code(), 2);
            assert_eq!(result.edges[0].state, DependencyStackEdgeRefreshState::Held);
            assert!(result.edges[0]
                .unresolvable_reason
                .as_ref()
                .unwrap()
                .contains("new major"));
        } else {
            let result = stack_outdated_for_component(&component, dir.path()).unwrap();
            assert_eq!(result.exit_code(), 2);
            assert_eq!(
                serde_json::to_value(&result.edges[0]).unwrap()["state"],
                "held"
            );
        }
        server.join().unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pin")).unwrap(),
        "0.9.3\n"
    );
}

#[test]
fn version_file_unreachable_registry_is_never_current() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pin"), "0.9.3\n").unwrap();
    let component = consumer(dir.path(), serde_json::json!({"npm":"@org/tool"}), true);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    TEST_BASE.with(|base| *base.borrow_mut() = Some(url));
    let result = stack_refresh_for_component(&component, dir.path(), false, true).unwrap();
    assert_eq!(result.exit_code(), 2);
    assert_eq!(
        result.edges[0].state,
        DependencyStackEdgeRefreshState::Unresolvable
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pin")).unwrap(),
        "0.9.3\n"
    );
}

#[test]
fn version_file_invalid_registry_response_is_unresolvable() {
    for body in [r#"{"dist-tags":{"latest":"not-semver"}}"#, "not json"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pin"), "0.9.3\n").unwrap();
        let component = consumer(dir.path(), serde_json::json!({"npm":"tool"}), false);
        let server = fixture(vec![("200 OK", body)]);
        let result = stack_refresh_for_component(&component, dir.path(), false, true).unwrap();
        server.join().unwrap();
        assert_eq!(result.exit_code(), 2);
        assert_eq!(result.current_count, 0);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("pin")).unwrap(),
            "0.9.3\n"
        );
    }
}

#[test]
fn version_file_github_clean_and_incomplete_comparisons() {
    let crowded_page = serde_json::json!(vec![
        serde_json::json!({"tag_name":"other-v99.0.0","draft":false,"prerelease":false});
        100
    ])
    .to_string();
    for (prefix, comparison, verdict) in [
        (
            Some("data-machine"),
            r#"{"total_commits":1,"commits":[{"commit":{"message":"fix: compatible"}}]}"#,
            Some(false),
        ),
        (
            None,
            r#"{"total_commits":2,"commits":[{"commit":{"message":"fix: compatible"}}]}"#,
            None,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pin = dir.path().join("pin");
        let mut source = serde_json::json!({"github_release":"org/tool"});
        let (locked, newest_tag, mut releases) = if let Some(prefix) = prefix {
            source["prefix"] = serde_json::json!(prefix);
            let releases = r#"[
                {"tag_name":"data-machine-v0.280.0","draft":false,"prerelease":false},
                {"tag_name":"data-machine-v0.283.0","draft":false,"prerelease":false},
                {"tag_name":"data-machine-v0.282.0","draft":false,"prerelease":false},
                {"tag_name":"v9.0.0","draft":false,"prerelease":false},
                {"tag_name":"data-machine-business-v9.0.0","draft":false,"prerelease":false},
                {"tag_name":"data-machine-9.0.0","draft":false,"prerelease":false},
                {"tag_name":"data-machine-v8.0.0","draft":true,"prerelease":false},
                {"tag_name":"data-machine-v7.0.0","draft":false,"prerelease":true},
                {"tag_name":"data-machine-v6.0.0-beta.1","draft":false,"prerelease":false}
            ]"#;
            (
                "0.274.1",
                "data-machine-v0.283.0",
                vec![("200 OK", crowded_page.as_str()), ("200 OK", releases)],
            )
        } else {
            (
                "1.0.0",
                "1.0.1",
                vec![(
                    "200 OK",
                    r#"[{"tag_name":"1.0.1","draft":false,"prerelease":false}]"#,
                )],
            )
        };
        std::fs::write(&pin, locked).unwrap();
        let mut component = consumer(dir.path(), source, false);
        if prefix.is_some() {
            component.dependency_stack[0].policy = Some(
                serde_json::from_value(serde_json::json!({"breaking":"commit-markers"})).unwrap(),
            );
        }
        releases.push(("200 OK", comparison));
        let server = fixture(releases);
        let result = stack_refresh_for_component(&component, dir.path(), true, true).unwrap();
        let requests = server.join().unwrap();
        assert_eq!(result.updated_count, 1, "{result:?}");
        assert_eq!(result.edges[0].newest_tag.as_deref(), Some(newest_tag));
        assert_eq!(result.edges[0].breaking, verdict);
        let releases_url = "/repos/org/tool/releases?per_page=100";
        let mut expected = vec![releases_url.to_owned()];
        if prefix.is_some() {
            expected.push(format!("{releases_url}&page=2"));
        }
        let from_tag =
            prefix.map_or_else(|| locked.to_owned(), |prefix| format!("{prefix}-v{locked}"));
        expected.push(format!("/repos/org/tool/compare/{from_tag}...{newest_tag}"));
        assert_eq!(requests, expected);
        assert_eq!(std::fs::read_to_string(&pin).unwrap(), locked);
    }
}

#[test]
fn version_file_git_commit_markers() {
    for (locked, newest, message, notes, reason) in [
        ("0.274.1", "0.283.0", "feat: compatible", None, None),
        (
            "0.274.1",
            "0.283.0",
            "feat!: drop API",
            None,
            Some("feat!: drop API"),
        ),
        (
            "0.274.1",
            "0.283.0",
            "fix: adjust API\n\nBREAKING-CHANGE: drop API",
            None,
            Some("BREAKING-CHANGE: drop API"),
        ),
        (
            "0.274.1",
            "0.283.0",
            "fix: compatible",
            Some("BREAKING CHANGE: drop API"),
            Some("release notes for data-machine-v0.283.0"),
        ),
        (
            "1.9.0",
            "2.0.0",
            "fix: compatible",
            None,
            Some("major version changes"),
        ),
    ] {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            crate::git::run_git(repo.path(), args, "prepare release range fixture").unwrap()
        };
        let commit = |message| {
            git(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.com",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ]);
        };
        git(&["init", "-q"]);
        commit("initial commit");
        git(&["tag", &format!("data-machine-v{locked}")]);
        commit(message);
        let newest_tag = format!("data-machine-v{newest}");
        if let Some(notes) = notes {
            git(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.com",
                "tag",
                "-a",
                &newest_tag,
                "-m",
                notes,
            ]);
        } else {
            git(&["tag", &newest_tag]);
        }

        let dir = tempfile::tempdir().unwrap();
        let pin = dir.path().join("pin");
        std::fs::write(&pin, locked).unwrap();
        let mut component = consumer(
            dir.path(),
            serde_json::json!({"repo":repo.path(), "prefix":"data-machine"}),
            false,
        );
        component.dependency_stack[0].policy =
            Some(serde_json::from_value(serde_json::json!({"breaking":"commit-markers"})).unwrap());
        let result = stack_refresh_for_component(&component, dir.path(), true, true).unwrap();
        assert_eq!(result.updated_count, 1, "{result:?}");
        let edge = &result.edges[0];
        assert_eq!(edge.newest_tag.as_deref(), Some(newest_tag.as_str()));
        assert_eq!(edge.breaking, Some(reason.is_some()), "{edge:?}");
        assert_eq!(result.breaking, reason.is_some());
        match reason {
            Some(reason) => assert!(
                edge.breaking_reasons
                    .iter()
                    .any(|actual| actual.contains(reason)),
                "{edge:?}"
            ),
            None => assert!(edge.breaking_reasons.is_empty(), "{edge:?}"),
        }
        assert_eq!(std::fs::read_to_string(&pin).unwrap(), locked);
    }
}

#[test]
fn version_file_rejects_escaping_paths() {
    let dir = tempfile::tempdir().unwrap();
    assert!(super::stack_source::version_file_path(dir.path(), "../pin").is_err());
    assert!(super::stack_source::version_file_path(dir.path(), "/tmp/pin").is_err());
}
