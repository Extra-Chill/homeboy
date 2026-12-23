//! Host placement policy end to end through the real CLI (#20282).
//!
//! `HOMEBOY_HOST_POLICY_PATH` is the test-only override for the root-owned
//! `/etc/homeboy/policy.json`; it can only add a host layer, never relax one.

use std::process::Output;

use homeboy_core::placement_policy::HOST_POLICY_PATH_ENV;
use homeboy_core::test_support::{bounded_output, HermeticTestContext, TestBinary};

fn run(context: &HermeticTestContext, policy: Option<&std::path::Path>, args: &[&str]) -> Output {
    let mut command = context.command(TestBinary::HomeboyFixture);
    command.env("GITHUB_ACTIONS", "true");
    match policy {
        Some(path) => command.env(HOST_POLICY_PATH_ENV, path),
        None => command.env_remove(HOST_POLICY_PATH_ENV),
    };
    command.args(args);
    bounded_output(command)
}

/// Configures a Lab whose SSH server refuses this controller's key. The answer
/// is local and permanent, so no command waits out connection retries.
/// Returns the `PATH` that resolves `ssh` to that refusal.
fn configure_refusing_lab(context: &HermeticTestContext) -> std::ffi::OsString {
    let servers = context.config_dir().join("servers");
    std::fs::create_dir_all(&servers).expect("servers directory");
    std::fs::write(
        servers.join("lab.json"),
        r#"{"host":"fixture.invalid","user":"fixture","runner":{"workspace_root":"/fixture","homeboy_path":"/fixture/homeboy"}}"#,
    )
    .expect("write configured runner");
    let bin = context.root().join("bin");
    std::fs::create_dir_all(&bin).expect("ssh fixture directory");
    homeboy_test_support::write_executable(
        &bin.join("ssh"),
        "#!/bin/sh\necho 'fixture@fixture.invalid: Permission denied (publickey).' >&2\nexit 255\n",
        0o755,
    )
    .expect("write ssh fixture");
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&inherited)))
        .expect("fixture PATH")
}

fn envelope(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "expected a JSON envelope ({error}): stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn error_code(output: &Output) -> Option<String> {
    envelope(output)
        .pointer("/diagnostics/code")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

const COOK: &[&str] = &[
    "--placement",
    "local",
    "agent-task",
    "cook",
    "--backend",
    "fixture",
    "--prompt",
    "host policy admission",
    "--max-attempts",
    "1",
    "--no-finalize",
];

#[test]
fn host_policy_owns_local_placement() {
    let context = HermeticTestContext::new();
    let policy = context.root().join("policy.json");
    std::fs::write(&policy, r#"{"placement":{"local":"denied"}}"#).expect("write host policy");
    let policy_text = policy.to_str().expect("policy path");

    // Without a host policy, local placement is allowed and user-owned.
    let shown = envelope(&run(
        &context,
        None,
        &["config", "show", "/placement/local"],
    ));
    assert_eq!(shown["data"]["value"], "allowed", "{shown}");
    assert_eq!(shown["data"]["source"], "builtin", "{shown}");
    let lint = run(
        &context,
        None,
        &[
            "--placement",
            "local",
            "review",
            "lint",
            "missing-component",
        ],
    );
    assert_ne!(
        error_code(&lint).as_deref(),
        Some("placement.local_denied_by_host"),
        "no policy must keep today's local placement"
    );

    // A denying host policy refuses explicit local review lint before any work.
    let lint = run(
        &context,
        Some(&policy),
        &[
            "--placement",
            "local",
            "review",
            "lint",
            "missing-component",
        ],
    );
    let error = envelope(&lint);
    assert_eq!(
        error_code(&lint).as_deref(),
        Some("placement.local_denied_by_host"),
        "{error}"
    );
    let message = error["diagnostics"]["message"].as_str().unwrap_or_default();
    assert!(message.contains(policy_text), "{message}");
    assert!(message.contains("homeboy runner doctor"), "{message}");
    assert!(message.contains("homeboy runner connect"), "{message}");
    assert!(!message.contains("--placement"), "{message}");

    // A local-only review shape cannot reach Lab, so it is refused too.
    let changed = run(
        &context,
        Some(&policy),
        &["review", "lint", "missing-component", "--changed-only"],
    );
    assert_eq!(
        error_code(&changed).as_deref(),
        Some("placement.local_denied_by_host")
    );

    // Cook with an explicit local placement is refused at admission.
    let cook = run(&context, Some(&policy), COOK);
    assert_eq!(
        error_code(&cook).as_deref(),
        Some("placement.local_denied_by_host"),
        "{}",
        envelope(&cook)
    );

    // The host owns the key: `config set` names the policy file.
    let set = run(
        &context,
        Some(&policy),
        &["config", "set", "/placement/local", r#""allowed""#],
    );
    assert!(!set.status.success());
    let set_error = envelope(&set);
    assert_eq!(
        set_error["diagnostics"]["code"], "config.invalid_value",
        "{set_error}"
    );
    assert!(
        set_error["diagnostics"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains(policy_text),
        "{set_error}"
    );

    // Config show reports the effective value and its source.
    let shown = envelope(&run(&context, Some(&policy), &["config", "show"]));
    assert_eq!(
        shown["data"]["placement_policy"]["local"], "denied",
        "{shown}"
    );
    assert_eq!(
        shown["data"]["placement_policy"]["source"]["kind"], "host_policy",
        "{shown}"
    );
}

/// #20972: `agent-task recover` on a Cook this controller owns coordinates; it
/// is not a workload. A denying host with a configured Lab must reach the
/// recovery handler, which places the step's own work, and must still refuse
/// an explicit local placement.
#[test]
fn recover_on_a_denying_host_reaches_the_recovery_handler() {
    const COOK_ID: &str = "owned-cook";
    let context = HermeticTestContext::new();
    // Every process, including the daemon the Cook starts, reads this file.
    // Local placement is allowed until the controller owns a finished Cook.
    let policy = context.root().join("policy.json");
    std::fs::write(&policy, r#"{"placement":{"local":"allowed"}}"#).expect("write host policy");
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture(COOK_ID);
    let registered = run(
        &context,
        Some(&policy),
        &[
            "component",
            "create",
            "--local-path",
            checkout.to_str().unwrap(),
        ],
    );
    assert!(registered.status.success(), "{}", envelope(&registered));
    let worktree = context.root().join("owned-cook-worktree");
    let worktree = worktree.to_str().unwrap();
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &["worktree", "add", "-b", "owned-cook-task", worktree],
    );
    let cook = run(
        &context,
        Some(&policy),
        &[
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--wait",
            "--run-id",
            COOK_ID,
            "--repo",
            COOK_ID,
            "--backend",
            "fixture",
            "--prompt",
            "finish before the denial",
            "--base",
            "main",
            "--cwd",
            worktree,
            "--to-worktree",
            worktree,
            "--verify",
            "true",
            "--max-attempts",
            "1",
            "--no-finalize",
        ],
    );
    let cook = String::from_utf8_lossy(&cook.stdout);
    assert!(
        cook.contains("Cook terminal"),
        "the Cook did not finish: {cook}"
    );
    std::fs::write(&policy, r#"{"placement":{"local":"denied"}}"#).expect("deny local placement");
    let path = configure_refusing_lab(&context);
    let recover = |flags: &[&str]| {
        let mut args = vec!["agent-task", "recover", COOK_ID];
        args.extend(flags);
        let mut command = context.command(TestBinary::HomeboyFixture);
        command
            .env("GITHUB_ACTIONS", "true")
            .env(HOST_POLICY_PATH_ENV, &policy)
            .env("PATH", &path)
            .args(args);
        bounded_output(command)
    };

    // Each form is answered by the recovery handler, whatever it decides.
    for flags in [
        &[][..],
        &["--placement", "lab"],
        &["--regate"],
        &["--regate", "--placement", "lab"],
        &["--publish-partial"],
        &["--title", "fix: recovered"],
        &["--candidate-ref", "HEAD", "--reason", "adopt the candidate"],
    ] {
        let output = recover(flags);
        let result = envelope(&output);
        assert_ne!(
            error_code(&output).as_deref(),
            Some("placement.local_denied_by_host"),
            "{flags:?}: {result}"
        );
        assert_eq!(result["operation"], "recover", "{flags:?}: {result}");
        assert!(
            result["data"]["run_id"]
                .as_str()
                .is_some_and(|run_id| run_id.starts_with(COOK_ID)),
            "{flags:?} did not reach the recovery handler: {result}"
        );
    }

    for placement in ["local", "lab-or-local"] {
        for flags in [&[][..], &["--regate"]] {
            let refused = recover(&[flags, &["--placement", placement]].concat());
            assert_eq!(
                error_code(&refused).as_deref(),
                Some("placement.local_denied_by_host"),
                "{placement} {flags:?}: {}",
                envelope(&refused)
            );
        }
    }
}

/// #18416: `worktree cleanup` without a runner cleans this host's worktrees, so
/// neither controller pressure nor a denying host policy may refuse it or send
/// it to the configured Lab. A runner target and workloads keep their routing.
#[test]
fn worktree_cleanup_runs_on_the_host_whose_worktrees_it_cleans() {
    let context = HermeticTestContext::new();
    let policy = context.root().join("policy.json");
    let set_local = |local: &str| {
        std::fs::write(&policy, format!(r#"{{"placement":{{"local":"{local}"}}}}"#))
            .expect("write host policy");
    };
    set_local("denied");
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("fixture");
    let git = homeboy_core::test_support::run_git_fixture_command;
    let origin = context.root().join("origin.git");
    let origin = origin.to_str().unwrap();
    git(&checkout, &["init", "-q", "--bare", origin]);
    git(&checkout, &["remote", "add", "origin", origin]);
    git(&checkout, &["push", "-q", "-u", "origin", "main"]);
    let registered = run(
        &context,
        Some(&policy),
        &[
            "component",
            "create",
            "--local-path",
            checkout.to_str().unwrap(),
        ],
    );
    assert!(registered.status.success(), "{}", envelope(&registered));
    let [merged, dirty, unpushed] = ["merged", "dirty", "unpushed"].map(|branch| {
        let created = envelope(&run(
            &context,
            Some(&policy),
            &[
                "worktree",
                "create",
                "fixture",
                "--branch",
                branch,
                "--from",
                "origin/main",
            ],
        ));
        std::path::PathBuf::from(
            created
                .pointer("/data/record/worktree_path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_else(|| panic!("no worktree was created: {created}")),
        )
    });
    std::fs::write(dirty.join("notes.txt"), "uncommitted work").expect("dirty worktree");
    std::fs::write(unpushed.join("work.txt"), "unpushed work").expect("unpushed worktree");
    git(&unpushed, &["add", "work.txt"]);
    git(&unpushed, &["commit", "-q", "-m", "unpushed work"]);

    let path = configure_refusing_lab(&context);

    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let warm = format!("{cpus},{cpus},{cpus}");
    let hot = "100000,100000,100000".to_string();
    // No CI marker: a non-interactive shell under pressure is refused.
    let run_loaded = |load: &str, args: &[&str]| {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command
            .env_remove("GITHUB_ACTIONS")
            .env(HOST_POLICY_PATH_ENV, &policy)
            .env("PATH", &path)
            .env("HOMEBOY_TEST_LOAD_AVERAGES", load)
            .args(args);
        bounded_output(command)
    };
    let assert_ran_here = |output: &Output, case: &str| {
        let result = envelope(output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{case}: {result}\n{stderr}");
        assert_eq!(
            result["data"]["worktrees"]["counts"]["candidates"], 1,
            "{case}: {result}"
        );
        assert!(!stderr.contains("Lab"), "{case}: {stderr}");
    };

    for (local, load) in [
        ("denied", "0,0,0"),
        ("allowed", warm.as_str()),
        ("allowed", hot.as_str()),
        ("denied", hot.as_str()),
    ] {
        set_local(local);
        for placement in [&[][..], &["--placement", "local"]] {
            let args = [placement, &["worktree", "cleanup", "--dry-run"]].concat();
            assert_ran_here(
                &run_loaded(load, &args),
                &format!("local {local}, load {load}, {args:?}"),
            );
        }
    }

    // A runner's worktrees are not this host's: the refusing Lab answers.
    for target in [&["--runner", "lab"][..], &["--placement", "lab"]] {
        let args = [target, &["worktree", "cleanup", "--apply"]].concat();
        let output = run_loaded("0,0,0", &args);
        let result = envelope(&output);
        assert!(!output.status.success(), "{args:?}: {result}");
        assert!(result.to_string().contains("lab"), "{args:?}: {result}");
        assert!(
            result.pointer("/data/worktrees").is_none(),
            "{args:?}: {result}"
        );
        assert!(merged.exists(), "{args:?} cleaned this host");
    }
    let workload = run_loaded("0,0,0", &["review", "lint", "fixture"]);
    assert_eq!(
        error_code(&workload).as_deref(),
        Some("placement.local_denied_by_host"),
        "{}",
        envelope(&workload)
    );

    // Applying on the denying, hot host removes only the safe worktree.
    assert_ran_here(
        &run_loaded(&hot, &["worktree", "cleanup", "--apply"]),
        "apply",
    );
    assert!(!merged.exists(), "the merged worktree was not removed");
    assert!(dirty.join("notes.txt").exists(), "dirty work was removed");
    assert!(
        unpushed.join("work.txt").exists(),
        "unpushed work was removed"
    );
}
