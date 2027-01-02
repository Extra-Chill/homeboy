use std::{fs, path::Path, process::Command};

use homeboy_core::observation::ObservationStore;
use homeboy_core::test_support::{HermeticTestContext, TestBinary};
use serde_json::{json, Value};

#[test]
fn extension_update_all_keeps_setup_output_off_stdout() {
    let context = HermeticTestContext::new();
    let source = context.root().join("source");
    fs::create_dir(&source).unwrap();
    let manifest = source.join("noisy-setup.json");
    fs::write(&manifest, r#"{"name":"Noisy setup","version":"1.0.0"}"#).unwrap();
    git(&source, &["init", "-qb", "main"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "Initial extension"]);

    let sidecar = context.root().join("setup.json");
    let cli = |args: &[&str]| {
        let output = context
            .command(TestBinary::HomeboyFixture)
            .current_dir(context.root())
            .args(["--placement", "local"])
            .args(args)
            .env("GITHUB_ACTIONS", "true")
            .env("HOMEBOY_EXTENSION_SETUP_RESULT_FILE", &sidecar)
            .env("FIXTURE_API_TOKEN", "fixture-setup-credential")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let result = serde_json::from_str::<Value>(&stdout)
            .unwrap_or_else(|error| panic!("{args:?} emitted invalid JSON: {error}\n{stdout}"));
        (result, String::from_utf8(output.stderr).unwrap())
    };
    let source_url = format!("file://{}", source.display());
    cli(&["extension", "install", &source_url, "--id", "noisy-setup"]);
    // Installs pin their checkout; a branch with an upstream can pull in place.
    let installed = context.config_dir().join("extensions/noisy-setup");
    git(&installed, &["checkout", "-q", "main"]);

    fs::write(
        &manifest,
        json!({
            "name": "Noisy setup", "version": "1.0.1",
            "executable": { "runtime": {
                "setup_command": "echo setup-script-stdout \"$FIXTURE_API_TOKEN\"; echo setup-script-stderr >&2"
            }}
        })
        .to_string(),
    )
    .unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "Add noisy setup"]);

    let (result, stderr) = cli(&["extension", "update", "--all"]);
    assert_eq!(
        result["data"]["command"], "extension.update_all",
        "{result}"
    );
    assert_eq!(result["data"]["updated"][0]["extension_id"], "noisy-setup");
    assert!(stderr.contains("setup-script-stdout"), "{stderr}");
    assert!(stderr.contains("setup-script-stderr"), "{stderr}");
    assert!(!stderr.contains("fixture-setup-credential"), "{stderr}");

    let setup: Value = serde_json::from_slice(&fs::read(sidecar).unwrap()).unwrap();
    assert_eq!(setup["status"], "succeeded");
    let store = ObservationStore::open_readonly_in_roots(&context.path_roots()).unwrap();
    for (stream, other) in [("stdout", "stderr"), ("stderr", "stdout")] {
        let artifact = store
            .get_artifact(setup["artifacts"][stream].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(artifact.run_id, setup["run_id"].as_str().unwrap());
        assert_eq!(artifact.kind, format!("extension-setup-{stream}"));
        let log = fs::read_to_string(artifact.path).unwrap();
        assert!(log.contains(&format!("setup-script-{stream}")), "{log}");
        assert!(!log.contains(&format!("setup-script-{other}")), "{log}");
        assert!(!log.contains("fixture-setup-credential"), "{log}");
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}
