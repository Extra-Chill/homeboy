use super::{cook_pull_request_refs, resolve_cook_destination};
use crate::cli_surface::{Cli, Commands};
use clap::Parser;
use std::process::Command;

#[cfg(unix)]
#[test]
fn cook_pr_refs_resolve_for_linked_worktree_and_repo_preview_with_fake_gh() {
    let root = tempfile::tempdir().expect("fixture root");
    let repository = root.path().join("repository");
    std::fs::create_dir(&repository).expect("repository directory");
    let run_git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&repository)
            .output()
            .expect("git command");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&["init", "-q", "--initial-branch=main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::write(repository.join("tracked"), "base\n").expect("tracked file");
    run_git(&["add", "tracked"]);
    run_git(&["commit", "-qm", "base"]);
    run_git(&["branch", "release"]);
    let linked = root.path().join("linked");
    run_git(&[
        "worktree",
        "add",
        "-qb",
        "feature",
        linked.to_str().unwrap(),
    ]);

    run_git(&[
        "-C",
        linked.to_str().unwrap(),
        "commit",
        "--allow-empty",
        "-qm",
        "PR work",
    ]);
    let pr_head = homeboy::core::git::run_git(&linked, &["rev-parse", "HEAD"], "PR head").unwrap();
    let bin = tempfile::tempdir().expect("fake gh bin");
    let gh = bin.path().join("gh");
    let pr = r#"{"base":{"ref":"release","repo":{"default_branch":"release"}},"head":{"ref":"feature"}}"#;
    let pr_view =
        r#"{"number":1895,"state":"OPEN","baseRefName":"release","headRefName":"feature"}"#;
    let pr_script = format!(
        "#!/bin/sh\ncase \"$1 $2\" in 'pr view') printf '%s' '{pr_view}';; *) printf '%s' '{pr}';; esac\n"
    );
    homeboy_test_support::write_executable(&gh, &pr_script, 0o755).expect("fake gh");

    crate::test_support::with_isolated_home(|_| {
        // PATH is process-global: stage the fake `gh` only while the
        // isolated-home guard holds the shared environment lock, so a
        // concurrently restoring test cannot swap the real `gh` back in.
        let _path = homeboy::core::test_support::EnvVarGuard::set(
            "PATH",
            format!(
                "{}:{}",
                bin.path().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        assert_eq!(
            cook_pull_request_refs("https://github.com/example/repo/pull/1895", false)
                .map(|refs| (refs.base, refs.head))
                .expect("canonical PR refs"),
            ("release".to_string(), "feature".to_string())
        );
        // REST reports a merged PR as closed with `merged: true`.
        let merged = r#"{"state":"closed","merged":true,"base":{"ref":"release","repo":{"default_branch":"release"}},"head":{"ref":"feature"}}"#;
        homeboy_test_support::write_executable(
            &gh,
            &format!("#!/bin/sh\nprintf '%s' '{merged}'\n"),
            0o755,
        )
        .expect("fake gh");
        let error = cook_pull_request_refs("https://github.com/example/repo/pull/1895", false)
            .expect_err("merged PR is refused");
        assert_eq!(error.details["pull_request_state"], "MERGED", "{error:?}");
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "homeboy",
                "agent-task",
                "cook",
                "--preview",
                "--repo",
                repository.to_str().unwrap(),
                "--task-url",
                "https://github.com/example/repo/pull/1895",
                "--prompt",
                "fix it",
            ];
            argv.extend_from_slice(extra);
            let cli = Cli::try_parse_from(argv).expect("parse Cook");
            let Commands::AgentTask(command) = cli.command else {
                panic!("agent-task")
            };
            let super::super::AgentTaskCommand::Cook(args) = command.command else {
                panic!("cook")
            };
            *args
        };
        // Every launch is refused; one that a workflow step named also settles
        // its Cook, so the workflow does not read a failure (#20363).
        for cook_id in [None, Some("cook-workflow-member")] {
            let mut refused = parse(&[]);
            refused.cook_id = cook_id.map(str::to_string);
            let error =
                super::resolve_cook_pull_request(&mut refused).expect_err("merged PR is refused");
            assert!(error.message.contains("nothing to cook"), "{error:?}");
            if let Some(cook_id) = cook_id {
                use homeboy::agents::agent_task_lifecycle as lifecycle;
                let record = lifecycle::status(cook_id).expect("settled Cook");
                let state = lifecycle::CookRunState::of(&record);
                assert_eq!(state.status.as_str(), "superseded");
            }
        }
        homeboy_test_support::write_executable(&gh, &pr_script, 0o755).expect("fake gh");
        // A destination handle may not exist yet (including after issue ->
        // PR routing). It must not shadow the resolved repository checkout.
        let mut pending = parse(&["--workspace", "repository@not-created"]);
        assert_eq!(
            super::cook_pull_request_checkout(&pending).unwrap(),
            Some(repository.clone())
        );
        super::resolve_cook_pull_request(&mut pending).expect("pending workspace PR refs");
        assert_eq!(pending.base.as_deref(), Some("release"));
        assert_eq!(pending.head.as_deref(), Some("feature"));

        pending.dispatch.cwd = Some(root.path().join("missing").display().to_string());
        pending
            .dispatch
            .repo
            .set_primary("unresolved-repository".into());
        assert_eq!(super::cook_pull_request_checkout(&pending).unwrap(), None);
        super::resolve_cook_pull_request(&mut pending).expect("PR refs without a checkout");
        assert_eq!(pending.base.as_deref(), Some("release"));
        assert_eq!(pending.head.as_deref(), Some("feature"));

        homeboy::core::worktree::record_active_for_test("repository@existing", &linked);
        pending.dispatch.workspace = Some("repository@existing".into());
        assert_eq!(
            super::cook_pull_request_checkout(&pending).unwrap(),
            Some(linked.clone())
        );

        let preview_destination = |extra: &[&str]| {
            let mut input = parse(extra);
            match crate::commands::agent_task::run::resolve_cook_repository(&mut input) {
                Ok(repository) => crate::commands::agent_task::run::resolve_cook_destination(
                    input,
                    repository.as_ref(),
                )
                .and_then(|args| {
                    crate::commands::agent_task::run::provision_cook_destination(
                        &args,
                        repository.as_ref(),
                        true,
                    )
                    .map(|provision| (args, provision))
                }),
                Err(error) => Err(error),
            }
        };
        // #20442: the PR head branch is checked out in another worktree, so
        // preview refuses PR rework and names the URL, branch and path.
        let held_by = std::fs::canonicalize(&linked).unwrap();
        for extra in [
            &[][..],
            &[
                "--head",
                "feature",
                "--base",
                "release",
                "--to-worktree",
                "repository@feature",
            ],
        ] {
            let error = preview_destination(extra).expect_err("claimed PR head is refused");
            let expected = format!(
                "https://github.com/example/repo/pull/1895 is a pull request, so Cook reworks its branch feature, which is checked out at {}. Pass an issue URL, or a fresh --head <branch> to start a new branch with the PR as context.",
                held_by.display()
            );
            assert_eq!(error.message, expected, "{error:?}");
            // Admission, which a launch runs before returning a task id,
            // refuses the same way.
            let mut admission = parse(extra);
            admission.preview = false;
            admission.gates.verify = vec!["true".to_string()];
            let error =
                crate::commands::agent_task::run::validate_cook_admission(&mut admission, None)
                    .expect_err("admission refuses the claimed PR head");
            assert_eq!(error.message, expected, "{error:?}");
        }
        // A --head other than the PR head starts a fresh branch with the PR
        // as context.
        let (resolved, preview) =
            preview_destination(&["--head", "fresh/branch"]).expect("fresh branch preview");
        assert_eq!(preview["action"], "planned_create", "{preview}");
        assert_eq!(preview["handle"], "repository@fresh-branch");
        assert_eq!(preview["branch"], "fresh/branch");
        assert_eq!(preview["intent"]["base"], "release");
        assert_eq!(resolved.head.as_deref(), Some("fresh/branch"));
        assert_eq!(
            resolved.dispatch.task_url.as_deref(),
            Some("https://github.com/example/repo/pull/1895")
        );
        let route = resolved.issue_resolution.as_ref().expect("route");
        assert_eq!(route["route"], "fresh_branch_pr_context");
        assert_eq!(route["pr_url"], "https://github.com/example/repo/pull/1895");
        // Once the PR head is free, PR rework provisions it.
        run_git(&["-C", linked.to_str().unwrap(), "checkout", "-q", "--detach"]);
        for extra in [
            &[][..],
            &[
                "--head",
                "feature",
                "--base",
                "release",
                "--to-worktree",
                "repository@feature",
            ],
        ] {
            let (resolved, preview) = preview_destination(extra).expect("preview PR destination");
            assert_eq!(preview["action"], "planned_create");
            assert_eq!(preview["handle"], "repository@feature");
            assert_eq!(preview["intent"]["base"], "release");
            assert_eq!(preview["intent"]["head"], "feature");
            assert_eq!(resolved.to_worktree.as_deref(), Some("repository@feature"));
            assert_eq!(resolved.base.as_deref(), Some("release"));
            assert_eq!(resolved.head.as_deref(), Some("feature"));
        }
        run_git(&["-C", linked.to_str().unwrap(), "checkout", "-q", "feature"]);
        run_git(&["branch", "fix/issue-7-repo"]);
        run_git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/repo.git",
        ]);
        std::fs::write(&gh, format!("#!/bin/sh\ncase \"$1 $2\" in 'api graphql') printf '[{{\"state\":\"OPEN\",\"url\":\"https://github.com/example/repo/pull/1895\"}}]';; 'api repos/example/repo/pulls/1895') printf '%s' '{pr}';; 'pr view') printf '%s' '{pr_view}';; *) exit 99;; esac\n")).unwrap();
        let mut issue = parse(&["--workspace", "repository@not-created"]);
        issue.dispatch.task_url = Some("https://github.com/example/repo/issues/7".into());
        let resolved = {
            let mut input = issue.clone();
            let repository = crate::commands::agent_task::run::resolve_cook_repository(&mut input)
                .expect("repository");
            resolve_cook_destination(input, repository.as_ref())
        }
        .expect("issue adopts canonical PR");
        assert_eq!(
            resolved.dispatch.task_url.as_deref(),
            Some("https://github.com/example/repo/pull/1895")
        );
        assert_eq!(resolved.head.as_deref(), Some("feature"));
        assert_eq!(resolved.base.as_deref(), Some("release"));
        assert_eq!(
            resolved.dispatch.workspace.as_deref(),
            Some("repository@not-created")
        );
        assert_eq!(
            homeboy::core::git::run_git(&linked, &["rev-parse", "HEAD"], "preserved PR head")
                .unwrap(),
            pr_head
        );
        // A TLS timeout is transient: the lookup retries and still adopts the PR.
        let flaked = bin.path().join("gh-flaked");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\nif [ ! -f {flag} ]; then touch {flag}; echo 'net/http: TLS handshake timeout' >&2; exit 1; fi\nprintf '[{{\"state\":\"OPEN\",\"url\":\"https://github.com/example/repo/pull/1895\"}}]'\n",
                flag = flaked.display()
            ),
        )
        .unwrap();
        let mut input = issue.clone();
        crate::commands::agent_task::run::resolve_cook_issue(&mut input)
            .expect("transient lookup failure is retried");
        assert_eq!(
            input.dispatch.task_url.as_deref(),
            Some("https://github.com/example/repo/pull/1895")
        );
        // A network fault resolving PR refs is GitHub being unreachable, not
        // a bad `task_url`: it is retried, then reported retryable.
        std::fs::write(
            &gh,
            "#!/bin/sh\necho 'Post \"https://api.github.com/graphql\": net/http: TLS handshake timeout' >&2\nexit 1\n",
        )
        .unwrap();
        let error = cook_pull_request_refs("https://github.com/example/repo/pull/1895", false)
            .expect_err("unreachable GitHub fails the lookup");
        assert_ne!(
            error.code.as_str(),
            "validation.invalid_argument",
            "{error:?}"
        );
        assert_eq!(error.retryable, Some(true), "{error:?}");
        assert!(
            error.message.contains("GitHub was unreachable"),
            "{error:?}"
        );
        std::fs::write(
            &gh,
            "#!/bin/sh\necho 'gh: Not Found (HTTP 404)' >&2\nexit 1\n",
        )
        .unwrap();
        let error = {
            let mut input = issue;
            let repository = crate::commands::agent_task::run::resolve_cook_repository(&mut input)
                .expect("repository");
            resolve_cook_destination(input, repository.as_ref())
        }
        .expect_err("lookup fails closed");
        assert!(error
            .message
            .contains("could not resolve issue's linked PRs"));
        std::fs::write(&gh, &pr_script).unwrap();
        // Issue #19791: a PR-URL Cook given a --to-worktree that does not
        // name the PR head uses the PR head instead of failing, and adopts a
        // supplied existing checkout of the PR head branch at another path.
        for (supplied, expected) in [("repo@other", "repository@feature")] {
            let resolved = {
                let mut input = parse(&["--to-worktree", supplied]);
                let repository =
                    crate::commands::agent_task::run::resolve_cook_repository(&mut input)
                        .expect("repository");
                resolve_cook_destination(input, repository.as_ref())
            }
            .expect("mismatched --to-worktree resolves to the PR head");
            assert_eq!(resolved.to_worktree.as_deref(), Some(expected));
            assert_eq!(resolved.head.as_deref(), Some("feature"));
            assert_eq!(resolved.base.as_deref(), Some("release"));
        }
        let mut adopted = parse(&["--to-worktree", "repository@existing"]);
        super::resolve_cook_pull_request(&mut adopted).expect("existing PR head checkout");
        assert_eq!(adopted.to_worktree.as_deref(), Some("repository@existing"));
        assert_eq!(adopted.head.as_deref(), Some("feature"));
        for extra in [vec!["--head", "feature", "--base", "other"]] {
            let error = {
                let mut input = parse(&extra);
                match crate::commands::agent_task::run::resolve_cook_repository(&mut input) {
                    Ok(repository) => resolve_cook_destination(input, repository.as_ref()),
                    Err(error) => Err(error),
                }
            }
            .expect_err("mismatched PR refs");
            assert!(
                error
                    .message
                    .contains("--base other does not match pull request"),
                "{error:?}"
            );
        }
        // A pull request in another repository is task context: its base
        // and head never become this checkout's destination.
        let mut input = parse(&[
            "--to-worktree",
            "repository@work",
            "--base",
            "trunk",
            "--head",
            "work",
        ]);
        input.dispatch.task_url = Some("https://github.com/example/other/pull/2951".into());
        let resolved = {
            let repository = crate::commands::agent_task::run::resolve_cook_repository(&mut input)
                .expect("repository");
            resolve_cook_destination(input, repository.as_ref())
        }
        .expect("cross-repository task PR resolves");
        assert_eq!(
            (resolved.base.as_deref(), resolved.head.as_deref()),
            (Some("trunk"), Some("work"))
        );

        let origin = root.path().join("origin.git");
        run_git(&["init", "-q", "--bare", origin.to_str().unwrap()]);
        run_git(&["remote", "set-url", "origin", origin.to_str().unwrap()]);
        run_git(&["push", "-q", "origin", "feature", "release"]);
        let _capacity =
            homeboy::core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        let fork =
            homeboy::core::git::run_git_trimmed(&repository, &["rev-parse", "release"]).unwrap();
        run_git(&["checkout", "-q", "release"]);
        run_git(&["commit", "--allow-empty", "-qm", "advance PR base"]);
        run_git(&["push", "-q", "origin", "release"]);
        let (preview, exit) = crate::commands::agent_task::run::preview_cook(
            parse(&[
                "--cwd",
                linked.to_str().unwrap(),
                "--head",
                "feature",
                "--backend",
                "fixture",
                "--no-finalize",
                "--verify",
                "true",
            ]),
            None,
        )
        .expect("preview from the PR worktree");
        assert_eq!(exit, 0, "{preview}");
        assert_eq!(preview["resolved"]["base_preparation"]["base_sha"], fork);
        assert!(preview["replay_argv"]
            .as_array()
            .unwrap()
            .windows(2)
            .any(|pair| pair[0] == "--prepared-base-sha" && pair[1] == fork));

        // Issue #20271: the Cook's workspace for the PR head was retired. A
        // PR-URL Cook re-materializes a fresh checkout of the PR head on the
        // same handle instead of refusing the retired record.
        run_git(&["-C", linked.to_str().unwrap(), "checkout", "-q", "--detach"]);
        homeboy::core::worktree::record_removed_for_test(
            "repository@feature",
            &root.path().join("retired"),
        );
        let plan = || {
            let mut input = parse(&[]);
            let repository = crate::commands::agent_task::run::resolve_cook_repository(&mut input)
                .expect("repository");
            resolve_cook_destination(input, repository.as_ref()).and_then(|args| {
                crate::commands::agent_task::run::provision_cook_destination(
                    &args,
                    repository.as_ref(),
                    true,
                )
                .map(|provision| (args, provision))
            })
        };
        let (resolved, preview) = plan().expect("retired PR workspace is re-materialized");
        assert_eq!(resolved.to_worktree.as_deref(), Some("repository@feature"));
        assert_eq!(resolved.head.as_deref(), Some("feature"));
        assert_eq!(preview["action"], "rematerialize", "{preview}");
        assert_eq!(preview["handle"], "repository@feature");
        assert_eq!(preview["intent"]["head"], "feature");
        assert_eq!(preview["rematerialize"]["branch"], "feature");
        assert_eq!(
            preview["rematerialize"]["head_sha"].as_str(),
            Some(pr_head.trim())
        );
        // A PR head gone from the remote cannot be re-materialized.
        run_git(&["push", "-q", "origin", ":feature"]);
        let error = plan().expect_err("missing PR head is refused");
        assert_eq!(error.details["reason"], "pr_head_missing", "{error:?}");
        // A head in a deleted repository, or in a fork without push access, is refused.
        for (head, reason) in [
            (r#"{"ref":"feature","repo":null}"#, "pr_head_missing"),
            (
                r#"{"ref":"feature","repo":{"full_name":"fork/repo"}}"#,
                "pr_head_not_pushable",
            ),
        ] {
            let pr = format!(
                r#"{{"base":{{"ref":"release","repo":{{"full_name":"example/repo","default_branch":"release"}}}},"head":{head}}}"#
            );
            std::fs::write(&gh, format!("#!/bin/sh\nprintf '%s' '{pr}'\n")).unwrap();
            let error = cook_pull_request_refs("https://github.com/example/repo/pull/1895", false)
                .expect_err("unusable PR head is refused");
            assert_eq!(error.details["reason"], reason, "{error:?}");
        }
    });
}
