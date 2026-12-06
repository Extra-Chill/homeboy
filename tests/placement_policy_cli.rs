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
