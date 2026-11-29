use std::fs;
use std::path::Path;
use std::process::Output;

use homeboy_core::test_support::{HermeticTestContext, TestBinary};

fn run_homeboy(context: &HermeticTestContext, args: &[&str]) -> Output {
    context
        .command(TestBinary::HomeboyFixture)
        .args(["--placement", "local"])
        .args(args)
        .output()
        .expect("run homeboy")
}

fn assert_success(output: Output, args: &[&str]) {
    assert!(
        output.status.success(),
        "homeboy {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_bench_extension(home: &Path) {
    let extension_dir = home.join(".config/homeboy/extensions/fixture-bench");
    fs::create_dir_all(&extension_dir).expect("create extension directory");
    fs::write(
        extension_dir.join("fixture-bench.json"),
        r#"{
            "name": "Fixture Bench",
            "version": "0.0.0",
            "structured_sidecars": { "bench.results": true },
            "bench": { "extension_script": "bench-runner.sh" }
        }"#,
    )
    .expect("write extension manifest");
    let script = extension_dir.join("bench-runner.sh");
    homeboy_test_support::write_executable(&script, r#"#!/bin/sh
cat > "$HOMEBOY_BENCH_RESULTS_FILE" <<JSON
{"component_id":"$HOMEBOY_COMPONENT_ID","iterations":${HOMEBOY_BENCH_ITERATIONS:-0},"scenarios":[{"id":"recovery","iterations":${HOMEBOY_BENCH_ITERATIONS:-0},"metrics":{"p95_ms":1.0}}],"metric_policies":{"p95_ms":{"direction":"lower_is_better"}}}
JSON
"#, 0o755)
    .expect("write bench runner");
}

fn write_package_rig(package: &Path, id: &str) {
    let rig_dir = package.join("rigs").join(id);
    fs::create_dir_all(&rig_dir).expect("create rig package");
    fs::write(
        rig_dir.join("rig.json"),
        format!(
            r#"{{
                "id": "{id}",
                "components": {{
                    "studio": {{
                        "path": "{}",
                        "extensions": {{ "fixture-bench": {{}} }}
                    }}
                }},
                "bench": {{ "default_component": "studio" }}
            }}"#,
            package.display()
        ),
    )
    .expect("write rig package");
}

fn install_then_remove_source_a(context: &HermeticTestContext, source_a: &Path) {
    let source_a_text = source_a.to_str().expect("source A path");
    assert_success(
        run_homeboy(context, &["rig", "install", source_a_text]),
        &["rig", "install", source_a_text],
    );
    fs::remove_dir_all(source_a).expect("remove source A");
}

#[test]
fn source_inventory_bounds_stale_worktrees_and_keeps_lossless_filtered_records() {
    let context = HermeticTestContext::new();
    let root = tempfile::tempdir().expect("worktree root");
    let active = root.path().join("active/worktree");
    let stale = root.path().join("old user's worktree/worktree");
    write_package_rig(&active, "active-rig");
    write_package_rig(&stale, "stale-rig");
    let active_path = active.to_str().expect("active path");
    let stale_path = stale.to_str().expect("stale path");
    let install = ["rig", "install", active_path];
    assert_success(run_homeboy(&context, &install), &install);
    install_then_remove_source_a(&context, &stale);

    let metadata_dir = context.config_dir().join("rig-sources");
    for index in 0..100 {
        let path = root.path().join(format!("historical-{index}/worktree"));
        fs::write(
            metadata_dir.join(format!("historical-{index}.json")),
            serde_json::json!({ "source": path, "package_path": path,
                "rig_path": path.join("rig.json"), "linked": true })
            .to_string(),
        )
        .expect("historical metadata");
    }
    fs::write(metadata_dir.join("broken.json"), "not json").expect("invalid metadata");

    let args = ["rig", "sources", "list"];
    let output = run_homeboy(&context, &args);
    let compact = String::from_utf8(output.stdout.clone()).expect("compact text");
    assert_success(output, &args);
    assert!(compact.contains("Rig sources: 1 active, 101 stale | Rigs: 1 active, 101 stale"));
    assert!(compact.contains("present | worktree"));
    assert!(compact.contains("active-rig"));
    assert!(compact.contains("94 more sources not shown"));
    assert!(compact.lines().count() <= 11);
    assert!(!compact.contains("config_path"));
    assert!(!compact.contains("rig.json"));

    let artifact = root.path().join("sources.json");
    let args = [
        "rig",
        "sources",
        "list",
        "--output",
        artifact.to_str().unwrap(),
    ];
    let output = run_homeboy(&context, &args);
    assert_eq!(output.stdout, compact.as_bytes());
    assert_success(output, &args);
    let full: serde_json::Value = serde_json::from_slice(&fs::read(artifact).unwrap()).unwrap();
    let report = &full["data"]["payload"]["payload"];
    assert_eq!(report["sources"].as_array().unwrap().len(), 102);
    assert_eq!(report["invalid"][0]["id"], "broken");

    let args = [
        "rig",
        "sources",
        "list",
        "--stale",
        "--rig",
        "stale-rig",
        "--source",
        stale_path,
        "--json",
    ];
    let output = run_homeboy(&context, &args);
    let filtered: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_success(output, &args);
    let report = &filtered["data"]["payload"]["payload"];
    assert_eq!(report["stale_source_count"], 1);
    assert_eq!(report["active_source_count"], 0);
    assert_eq!(report["stale_rig_count"], 1);
    let source = &report["sources"][0];
    let record = &source["rigs"][0];
    assert_eq!(source["package_path"], stale_path);
    assert_eq!(record["id"], "stale-rig");
    let stale_config = record["config_path"]
        .as_str()
        .expect("recorded config path");
    assert_eq!(source["next_action"], record["next_action"]);
    let action = source["next_action"].as_str().unwrap();
    let args = ["rig", "sources", "list", "--stale", "--source", "worktree"];
    let output = run_homeboy(&context, &args);
    let stale_only = String::from_utf8(output.stdout.clone()).expect("stale view");
    assert_success(output, &args);
    assert!(stale_only.contains("Rig sources: 0 active, 101 stale"));
    assert!(!stale_only.contains("active-rig"));

    let args = ["rig", "sources", "list", "--rig", "stale-rig"];
    let output = run_homeboy(&context, &args);
    let selected = String::from_utf8(output.stdout.clone()).expect("selected rig");
    assert_success(output, &args);
    assert!(selected.contains(action));

    let output = context
        .command(TestBinary::HomeboyFixture)
        .args(["--placement", "local"])
        .args(
            shlex::split(action)
                .expect("shell-safe action")
                .into_iter()
                .skip(1),
        )
        .output()
        .expect("execute generated cleanup command");
    assert_success(output, &[action]);
    assert!(fs::symlink_metadata(stale_config).is_err());
    assert!(!metadata_dir.join("stale-rig.json").exists());
    assert!(metadata_dir.join("active-rig.json").exists());
}

#[cfg(unix)]
#[test]
fn bench_repairs_missing_linked_rig_source_from_path_override() {
    let context = HermeticTestContext::new();
    let source_a = tempfile::tempdir().expect("source A");
    let checkout_b = tempfile::tempdir().expect("checkout B");
    write_bench_extension(context.home());
    write_package_rig(source_a.path(), "stale-rig");
    write_package_rig(checkout_b.path(), "stale-rig");
    install_then_remove_source_a(&context, source_a.path());

    let checkout_b_text = checkout_b.path().to_str().expect("checkout B path");
    let args = [
        "bench",
        "--rig",
        "stale-rig",
        "--path",
        checkout_b_text,
        "--iterations",
        "1",
    ];
    assert_success(run_homeboy(&context, &args), &args);

    let metadata = fs::read_to_string(context.config_dir().join("rig-sources/stale-rig.json"))
        .expect("refreshed source metadata");
    let metadata: serde_json::Value = serde_json::from_str(&metadata).expect("metadata JSON");
    let expected_package_path = checkout_b.path().to_string_lossy().into_owned();
    assert_eq!(
        metadata["package_path"].as_str(),
        Some(expected_package_path.as_str())
    );
}

#[test]
fn bench_recovery_preserves_conflicting_user_owned_rig() {
    let context = HermeticTestContext::new();
    let source_a = tempfile::tempdir().expect("source A");
    let checkout_b = tempfile::tempdir().expect("checkout B");
    write_bench_extension(context.home());
    write_package_rig(source_a.path(), "stale-rig");
    write_package_rig(checkout_b.path(), "stale-rig");
    install_then_remove_source_a(&context, source_a.path());

    let config_path = context.config_dir().join("rigs/stale-rig.json");
    fs::remove_file(&config_path).expect("remove stale rig link");
    let user_owned = r#"{ "id": "other-rig", "components": {} }"#;
    fs::write(&config_path, user_owned).expect("write conflicting user rig");

    let checkout_b_text = checkout_b.path().to_str().expect("checkout B path");
    let output = run_homeboy(
        &context,
        &[
            "bench",
            "--rig",
            "stale-rig",
            "--path",
            checkout_b_text,
            "--iterations",
            "1",
        ],
    );

    assert!(!output.status.success(), "conflicting rig must fail");
    assert!(String::from_utf8_lossy(&output.stdout).contains("refusing to replace"));
    assert_eq!(
        fs::read_to_string(config_path).expect("read user rig"),
        user_owned
    );
}
