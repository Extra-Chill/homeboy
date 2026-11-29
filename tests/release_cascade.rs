use homeboy_core::test_support::{write_component_registration, HermeticTestContext, TestBinary};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn checkout(context: &HermeticTestContext, id: &str, stack: Value) -> std::path::PathBuf {
    let path = context.root().join(id);
    fs::create_dir(&path).unwrap();
    let remote = context.root().join(format!("{id}.git"));
    git(
        context.root(),
        &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
    );
    git(&path, &["init", "-b", "main"]);
    git(&path, &["config", "user.name", "Cascade Test"]);
    git(&path, &["config", "user.email", "cascade@example.invalid"]);
    git(
        &path,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    fs::write(path.join("VERSION"), "1.0.0\n").unwrap();
    fs::write(path.join("CHANGELOG.md"), "# Changelog\n").unwrap();
    fs::write(
        path.join("homeboy.json"),
        json!({
            "id": id,
            "version_targets": [{"file":"VERSION", "pattern":"([0-9.]+)"}],
            "changelog_target": "CHANGELOG.md",
            "dependency_stack": stack,
        })
        .to_string(),
    )
    .unwrap();
    git(&path, &["add", "."]);
    git(&path, &["commit", "-m", "fix: repair fixture"]);
    git(&path, &["push", "-u", "origin", "main"]);
    write_component_registration(context.home(), id, &path);
    path
}

fn invoke(context: &HermeticTestContext, path: &Path, args: &[&str]) -> (bool, Value) {
    let output = context
        .command(TestBinary::HomeboyFixture)
        .args([
            "release",
            "root",
            "--path",
            path.to_str().unwrap(),
            "--cascade",
            "--skip-publish",
        ])
        .args(args)
        .current_dir(context.root())
        .output()
        .unwrap();
    let payload = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    (output.status.success(), payload)
}

#[test]
fn cascade_preview_is_stable_and_leaves_git_and_release_files_untouched() {
    let context = HermeticTestContext::new();
    let path = checkout(
        &context,
        "root",
        json!([
            {"upstream":"root","downstream":"absent","package":"pkg/root"},
            {"upstream":"root","downstream":"consumer","package":"pkg/root"}
        ]),
    );
    let consumer = checkout(&context, "consumer", json!([]));
    let git_state = |path: &Path| {
        (
            git(path, &["show-ref"]),
            git(path, &["worktree", "list", "--porcelain"]),
            fs::read(path.join(".git/index")).unwrap(),
            fs::read(path.join("VERSION")).unwrap(),
            fs::read(path.join("CHANGELOG.md")).unwrap(),
        )
    };
    let before = (git_state(&path), git_state(&consumer));
    let (success, preview) = invoke(&context, &path, &["--dry-run"]);
    assert!(success, "{preview:#}");
    let plan = &preview["data"]["cascade_plan"];
    assert_eq!(plan["applicable"], false, "{preview:#}");
    assert_eq!(plan["nodes"][0]["component"], "root");
    assert_eq!(plan["nodes"][0]["tag"], "v1.0.1");
    assert_eq!(plan["nodes"][1]["status"], "unregistered");
    assert_eq!(plan["nodes"][2]["status"], "blocked");
    assert!(plan["nodes"][2]["release_command"].is_string());
    let (_, repeated) = invoke(&context, &path, &["--dry-run"]);
    assert_eq!(repeated["data"]["cascade_plan"], *plan);
    assert_eq!(before, (git_state(&path), git_state(&consumer)));
}

#[test]
fn reviewed_cascade_applies_the_previewed_release() {
    let context = HermeticTestContext::new();
    let path = checkout(&context, "root", json!([]));
    let consumer = checkout(&context, "consumer", json!([]));
    install_pin_fixture(&context, &consumer);
    let (_, preview) = invoke(&context, &path, &["--dry-run", "--skip-checks"]);
    let plan = &preview["data"]["cascade_plan"];
    assert_eq!(plan["applicable"], true, "{preview:#}");
    assert_eq!(
        plan["nodes"][1]["dependency_updates"][0]["pins"][0]["package"]["manifest_section"],
        "require"
    );
    assert!(!consumer.join("must-not-run").exists());
    let (success, apply) = invoke(
        &context,
        &path,
        &[
            "--apply",
            "--cascade-plan",
            plan["id"].as_str().unwrap(),
            "--skip-checks",
        ],
    );
    assert!(success, "{apply:#}");
    assert_eq!(apply["data"]["cascade"]["released"][0]["tag"], "v1.0.1");
    assert_eq!(git(&path, &["tag"]).trim(), "v1.0.1");
    assert_eq!(
        apply["data"]["cascade"]["released"][1]["component_id"],
        "consumer"
    );
    assert_eq!(git(&consumer, &["tag"]).trim(), "v1.0.0\nv1.0.1");
    assert!(fs::read_to_string(consumer.join("pins.json"))
        .unwrap()
        .contains("1.0.1"));
}

fn install_pin_fixture(context: &HermeticTestContext, path: &Path) {
    let extension = context.config_dir().join("extensions/pin-fixture");
    fs::create_dir_all(&extension).unwrap();
    fs::write(extension.join("pin-fixture.json"), json!({
        "name": "Pin Fixture", "version": "1.0.0",
        "actions": [{"id":"release.update_dependency", "label":"Update pin", "type":"command", "command": "printf '%s\\n' '{\"require\":{\"root\":\"1.0.1\"}}' > pins.json"}]
    }).to_string()).unwrap();
    let config_path = path.join("homeboy.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["extensions"] = json!({"pin-fixture": {}});
    config["deps"] = json!({
        "schema": "homeboy-extension/dependency-adapter-manifest/v1", "id":"fixture", "version":1,
        "ecosystem":"fixture", "project_signals":{"root_files":["pins.json"]},
        "package_managers":[{"id":"fixture", "selection":{"default":true,"priority":1},
          "commands":{"status":{"command":"touch must-not-run"}},
          "package_identity":{"manifest":"pins.json", "name":"name", "dependencies":["require"]}}]
    });
    fs::write(config_path, config.to_string()).unwrap();
    fs::write(path.join("pins.json"), r#"{"require":{"root":"1.0.0"}}"#).unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-m", "chore: declare fixture pin"]);
    git(path, &["tag", "v1.0.0"]);
    git(path, &["push", "--tags", "origin", "main"]);
}

#[test]
fn reviewed_cascade_refuses_source_drift_before_release_mutation() {
    let context = HermeticTestContext::new();
    let path = checkout(&context, "root", json!([]));
    let (success, preview) = invoke(&context, &path, &["--dry-run"]);
    assert!(success, "{preview:#}");
    let plan = &preview["data"]["cascade_plan"];
    assert_eq!(plan["applicable"], true, "{preview:#}");
    git(
        &path,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "fix: change reviewed source",
        ],
    );
    let (success, apply) = invoke(
        &context,
        &path,
        &["--apply", "--cascade-plan", plan["id"].as_str().unwrap()],
    );
    assert!(!success, "{apply:#}");
    assert!(
        apply.to_string().contains("Cascade plan identity changed"),
        "{apply:#}"
    );
    assert_eq!(fs::read_to_string(path.join("VERSION")).unwrap(), "1.0.0\n");
    assert_eq!(git(&path, &["tag"]), "");
}
