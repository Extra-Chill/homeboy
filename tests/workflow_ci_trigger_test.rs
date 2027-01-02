use serde_yaml_ng::Value;

fn ci_workflow() -> Value {
    let raw = include_str!("../.github/workflows/ci.yml");
    serde_yaml_ng::from_str(raw).expect("ci.yml is valid YAML")
}

fn release_workflow() -> Value {
    let raw = include_str!("../.github/workflows/release.yml");
    serde_yaml_ng::from_str(raw).expect("release.yml is valid YAML")
}

// `on` is a YAML 1.1 boolean, so a YAML 1.1 parser may key the trigger map as `true`;
// handling both keeps the assertions implementable either way.
fn on_field(workflow: &Value) -> Value {
    workflow
        .get("on")
        .or_else(|| workflow.get(true.to_string().as_str()))
        .expect("ci.yml declares triggers via 'on'")
        .clone()
}

fn pull_request_trigger(workflow: &Value) -> Value {
    on_field(workflow)
        .get("pull_request")
        .expect("ci.yml triggers on pull_request")
        .clone()
}

// Issue #14704: a PR opened against a non-main base must run CI. Any `branches`
// filter on the pull_request trigger excludes stacked PRs, so the trigger must
// have no branch restriction.
#[test]
fn ci_pull_request_trigger_has_no_branch_filter() {
    let workflow = ci_workflow();
    let trigger = pull_request_trigger(&workflow);
    let trigger = trigger
        .as_mapping()
        .expect("pull_request trigger is a mapping");
    assert!(
        !trigger.contains_key(Value::String("branches".to_string())),
        "pull_request trigger must not filter by base branch"
    );
}

// Issue #14704: retargeting a PR emits `pull_request.edited`, which is not a
// default activity type, so the trigger must list `edited` explicitly.
#[test]
fn ci_pull_request_trigger_includes_edited_activity_type() {
    let workflow = ci_workflow();
    let types = pull_request_trigger(&workflow)
        .get("types")
        .and_then(|t| t.as_sequence().cloned())
        .expect("pull_request trigger declares explicit activity types");
    assert!(
        types.contains(&Value::String("edited".to_string())),
        "pull_request trigger must include 'edited' so base retargets schedule checks"
    );
}

#[test]
fn ci_lets_candidate_test_build_its_own_binary() {
    let workflow = ci_workflow();
    let job = &workflow["jobs"]["homeboy"];
    let inputs = &job["with"];
    assert_eq!(
        inputs["test-build-command"].as_str(),
        Some("cargo fetch --locked && cargo nextest run --workspace --no-run")
    );
    assert_eq!(inputs["test-shards"].as_str(), Some("1"));
    assert!(
        inputs
            .get("differential-gating")
            .is_none_or(|value| value.as_str() == Some("false")),
        "Candidate Test must build without differential gating"
    );

    let revision = job["uses"]
        .as_str()
        .and_then(|uses| uses.strip_prefix("Extra-Chill/homeboy-action/.github/workflows/ci.yml@"))
        .expect("CI uses the reusable Homeboy Action workflow");
    assert!(
        revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "CI must pin a full commit SHA, got `{revision}`"
    );
    assert_eq!(inputs["action-ref"].as_str(), Some(revision));

    let source_cache: Value =
        serde_yaml_ng::from_str(include_str!("../.github/workflows/source-cache.yml"))
            .expect("source-cache.yml is valid YAML");
    let action_checkout = source_cache["jobs"]["seed"]["steps"]
        .as_sequence()
        .expect("source cache declares steps")
        .iter()
        .find(|step| step["with"]["repository"].as_str() == Some("Extra-Chill/homeboy-action"))
        .expect("source cache checks out the Homeboy Action");
    assert_eq!(
        action_checkout["with"]["ref"].as_str(),
        Some(revision),
        "the source cache must be seeded with the action revision CI uses"
    );
}

fn gate_action_step<'a>(workflow: &'a Value, job: &str) -> &'a Value {
    workflow["jobs"][job]["steps"]
        .as_sequence()
        .unwrap_or_else(|| panic!("{job} declares steps"))
        .iter()
        .find(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|uses| uses.starts_with("Extra-Chill/homeboy-action@"))
        })
        .unwrap_or_else(|| panic!("{job} runs the Homeboy Action"))
}

fn gate_action_revision<'a>(workflow: &'a Value, job: &str) -> &'a str {
    gate_action_step(workflow, job)["uses"]
        .as_str()
        .and_then(|uses| uses.strip_prefix("Extra-Chill/homeboy-action@"))
        .expect("the Homeboy Action has a revision")
}

#[test]
fn release_gates_use_check_driver_version_without_waiting_for_source_build() {
    let workflow = release_workflow();
    let jobs = &workflow["jobs"];
    assert_eq!(
        jobs["check"]["outputs"]["driver-version"].as_str(),
        Some("${{ steps.driver-version.outputs.resolved-version }}")
    );
    for (job, version) in [
        (
            "check",
            "${{ steps.driver-version.outputs.resolved-version }}",
        ),
        ("gate-lint", "${{ needs.check.outputs.driver-version }}"),
        ("gate-test", "${{ needs.check.outputs.driver-version }}"),
    ] {
        let driver = jobs[job]["steps"]
            .as_sequence()
            .expect("driver job has steps")
            .iter()
            .find(|step| step["id"].as_str() == Some("driver"))
            .expect("driver job selects a binary");
        assert_eq!(driver["env"]["HOMEBOY_VERSION"].as_str(), Some(version));
        assert_eq!(
            driver["env"]["FORCE_SOURCE"].as_str(),
            Some("${{ inputs.use-source }}")
        );
        let action = gate_action_step(&workflow, job);
        assert_eq!(
            action["with"]["binary-path"].as_str(),
            Some("${{ steps.driver.outputs.binary-path }}")
        );
        if job != "check" {
            assert_eq!(jobs[job]["needs"].as_str(), Some("check"));
            assert!(action["continue-on-error"].is_null());
            let condition = jobs["prepare"]["if"].as_str().expect("push has a gate");
            assert!(condition.contains(&format!("needs.{job}.result == 'success'")));
        }
    }
}

#[test]
fn release_test_gate_requires_full_suite_without_a_push_base() {
    let workflow = release_workflow();
    let inputs = &gate_action_step(&workflow, "gate-test")["with"];
    assert_eq!(inputs["commands"].as_str(), Some("review test"));
    assert_eq!(inputs["scope"].as_str(), Some("full"));
    // The action appends explicit args even in full scope, so they must not
    // reintroduce --changed-since or any other test selector.
    assert_eq!(inputs["args"].as_str(), Some("--skip-lint"));
}

// Release lint/test gates must execute one reviewed Homeboy Action revision.
// A floating tag, or the two gates drifting apart, silently changes the gate
// contract between lint and test.
#[test]
fn release_quality_gates_share_one_pinned_action_revision() {
    let workflow = release_workflow();
    let lint = gate_action_revision(&workflow, "gate-lint");
    let test = gate_action_revision(&workflow, "gate-test");
    assert!(
        lint.len() == 40 && lint.chars().all(|c| c.is_ascii_hexdigit()),
        "release lint gate must pin a full commit SHA, got `{lint}`"
    );
    assert_eq!(
        lint, test,
        "release lint and test gates must share one revision"
    );
}

#[test]
fn release_publishes_the_homebrew_formula_after_verification() {
    let workflow = release_workflow();
    let jobs = &workflow["jobs"];
    let job = &jobs["publish-homebrew"];
    assert_eq!(
        job["needs"].as_sequence().expect("tap job declares needs"),
        &[Value::from("prepare"), Value::from("verify-published")]
    );
    assert_eq!(
        job["if"].as_str(),
        Some("${{ always() && needs.verify-published.result == 'success' }}")
    );
    assert!(jobs["host"]["env"]["HOMEBREW_TAP_TOKEN"].is_null());

    let steps = job["steps"].as_sequence().expect("tap job declares steps");
    let mint = steps
        .iter()
        .find(|step| step["uses"].as_str() == Some("actions/create-github-app-token@v3"))
        .expect("tap job mints an App token");
    let inputs = &mint["with"];
    for (key, value) in [
        ("client-id", "${{ secrets.HOMEBOY_APP_ID }}"),
        ("private-key", "${{ secrets.HOMEBOY_APP_PRIVATE_KEY }}"),
        ("owner", "Extra-Chill"),
        ("repositories", "homebrew-tap"),
    ] {
        assert_eq!(inputs[key].as_str(), Some(value));
    }
    let publish = steps
        .iter()
        .find(|step| {
            step["run"]
                .as_str()
                .is_some_and(|run| run.contains("/publish-homebrew-formula.sh"))
        })
        .expect("tap job runs the formula publisher");
    let token_id = mint["id"].as_str().expect("App token step has an ID");
    assert_eq!(
        publish["env"]["HOMEBREW_TAP_TOKEN"].as_str(),
        Some(format!("${{{{ steps.{token_id}.outputs.token }}}}").as_str())
    );
}

fn run_failed_sha_cache_cleanup(list_exit: &str) -> std::process::Output {
    let workflow = release_workflow();
    let step = workflow["jobs"]["clear-failure"]["steps"]
        .as_sequence()
        .expect("clear-failure declares steps")
        .iter()
        .find(|step| step["name"].as_str() == Some("Clear failed SHA cache"))
        .expect("clear-failure declares a cache cleanup step");
    let prefix = step["env"]["CACHE_KEY_PREFIX"]
        .as_str()
        .expect("cache cleanup declares its key prefix")
        .replace("${{ github.ref_name }}", "main");
    let script = step["run"].as_str().expect("cache cleanup is a run script");
    let mock = r#"
gh() {
  case "$1 $2" in
    'cache list')
      [[ "$*" == "cache list --repo example/project --key release-last-failed-main- --json id --jq .[].id" ]] || return 99
      if [[ "$LIST_EXIT" != 0 ]]; then return "$LIST_EXIT"; fi
      printf '123\n456\n'
      ;;
    'cache delete')
      printf '%s\n' "$*"
      # Simulate the first entry disappearing after the list call.
      [[ "$3" != 123 ]]
      ;;
    *) return 98 ;;
  esac
}
"#;
    let dir = tempfile::tempdir().expect("tempdir without a checkout");
    std::process::Command::new("bash")
        .args(["-e", "-c", &format!("{mock}\n{script}")])
        .current_dir(dir.path())
        .env("GITHUB_REPOSITORY", "example/project")
        .env("CACHE_KEY_PREFIX", prefix)
        .env("LIST_EXIT", list_exit)
        .output()
        .expect("run cache cleanup in bash")
}

#[test]
fn release_cache_cleanup_uses_repository_context_and_tolerates_absent_entries() {
    let output = run_failed_sha_cache_cleanup("0");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).expect("delete calls are UTF-8"),
        "cache delete 123 --repo example/project\ncache delete 456 --repo example/project\n"
    );
}

#[test]
fn release_cache_cleanup_fails_when_listing_fails() {
    let output = run_failed_sha_cache_cleanup("42");
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
}
