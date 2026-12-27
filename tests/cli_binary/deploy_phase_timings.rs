use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// An exact-ref deploy to a local target reports ordered per-component phase
/// timings, and `HOMEBOY_STATUS=1` surfaces `phase=` lines on redirected stderr.
#[test]
fn exact_ref_deploy_reports_ordered_phase_timings_and_status_lines() {
    let temp = tempfile::tempdir().expect("temp dir");
    let home = temp.path().join("home");
    let source = temp.path().join("source");
    let site = temp.path().join("site");
    for dir in [&home, &source, &site.join("plugins")] {
        std::fs::create_dir_all(dir).expect("fixture dir");
    }

    std::fs::write(source.join("fixture.php"), "<?php\n/* Version: 1.0.0 */\n").expect("source");
    std::fs::write(source.join(".gitignore"), "build/\n").expect("gitignore");
    std::fs::write(
        source.join("homeboy.json"),
        serde_json::json!({
            "id": "fixture",
            "remote_path": "plugins/fixture",
            "build_artifact": "build/fixture.php",
            "version_targets": [{ "file": "fixture.php", "pattern": "Version:\\s*([0-9.]+)" }],
            "scripts": { "build": ["mkdir -p build && cp fixture.php build/fixture.php"] },
        })
        .to_string(),
    )
    .expect("component manifest");
    git(&source, &["init", "-q"]);
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-qm", "fixture"]);
    let sha = String::from_utf8(git(&source, &["rev-parse", "HEAD"]).stdout)
        .expect("sha")
        .trim()
        .to_string();

    let site_arg = site.to_str().expect("site path");
    let source_arg = source.to_str().expect("source path");
    homeboy(
        &home,
        &[
            "server",
            "create",
            "local",
            "--host",
            "localhost",
            "--user",
            "test",
        ],
    );
    homeboy(
        &home,
        &[
            "project",
            "create",
            "site",
            "--server-id",
            "local",
            "--base-path",
            site_arg,
        ],
    );
    homeboy(
        &home,
        &["project", "components", "attach-path", "site", source_arg],
    );

    let out = temp.path().join("out.json");
    let deploy = homeboy(
        &home,
        &[
            "deploy",
            "site",
            "fixture",
            "--ref",
            &sha,
            "--confirm-dangerous",
            "--output",
            out.to_str().expect("out path"),
        ],
    );
    let stderr = String::from_utf8_lossy(&deploy.stderr);
    let output: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&out).expect("--output file")).expect("JSON output");
    let result = &output["data"]["results"][0];
    assert_eq!(result["status"], "deployed", "{output}\n{stderr}");

    let spans = result["phase_timings"]["spans"]
        .as_array()
        .unwrap_or_else(|| panic!("phase_timings missing: {result}"));
    let ids: Vec<&str> = spans
        .iter()
        .map(|span| span["id"].as_str().expect("span id"))
        .collect();
    assert_eq!(
        ids,
        [
            "source.materialize",
            "source.verify",
            "source.dependencies",
            "source.package_inputs",
            "build.built",
            "transfer",
            "verify.version",
            "hooks",
            "project.hooks",
            "project.smoke",
        ]
    );
    let starts: Vec<&str> = spans
        .iter()
        .map(|span| span["started_at"].as_str().expect("started_at"))
        .collect();
    assert!(
        starts.windows(2).all(|pair| pair[0] <= pair[1]),
        "{starts:?}"
    );
    assert!(spans.iter().all(|span| span["duration_ms"].is_number()));

    for id in ids {
        assert!(
            stderr.contains(&format!("phase={id} ")),
            "missing phase={id} status line in redirected stderr:\n{stderr}"
        );
    }
}

#[test]
fn monorepo_outdated_ref_and_receipt_check() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let source = temp.path().join("source");
    let site = temp.path().join("site");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&site).unwrap();
    for id in ["alpha", "beta"] {
        let dir = source.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.php"), "<?php\n/* Version: 1.0.0 */\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(dir.join("homeboy.json"), serde_json::json!({
            "id": id, "remote_path": format!("plugins/{id}"),
            "remote_url": "https://github.com/example/receipt-fixture",
            "build_artifact": format!("build/{id}.zip"),
            "extract_command": "unzip -oq {{artifact}} && rm {{artifact}}",
            "version_targets": [{"file":"main.php", "pattern":"Version:\\s*([0-9.]+)"}],
            "scripts": {"build": [format!("mkdir -p build && python3 -c \"import zipfile; z=zipfile.ZipFile('build/{id}.zip','w'); z.write('main.php','{id}/main.php'); z.close()\"")]}
        }).to_string()).unwrap();
    }
    git(&source, &["init", "-q"]);
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-qm", "initial"]);
    git(
        &source,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/receipt-fixture",
        ],
    );
    let sha = |source: &Path| {
        String::from_utf8(git(source, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string()
    };
    homeboy(
        &home,
        &[
            "server",
            "create",
            "local",
            "--host",
            "localhost",
            "--user",
            "test",
        ],
    );
    homeboy(
        &home,
        &[
            "project",
            "create",
            "site",
            "--server-id",
            "local",
            "--base-path",
            site.to_str().unwrap(),
        ],
    );
    for id in ["alpha", "beta"] {
        homeboy(
            &home,
            &[
                "project",
                "components",
                "attach-path",
                "site",
                source.join(id).to_str().unwrap(),
            ],
        );
    }
    homeboy(
        &home,
        &[
            "deploy",
            "site",
            "--all",
            "--ref",
            &sha(&source),
            "--confirm-dangerous",
        ],
    );
    std::fs::write(
        source.join("alpha/main.php"),
        "<?php\n/* Version: 1.1.0 */\n",
    )
    .unwrap();
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-qm", "alpha only"]);
    let head = sha(&source);
    let output = temp.path().join("result.json");
    let read_result = || -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap()
    };
    homeboy(
        &home,
        &[
            "deploy",
            "site",
            "--outdated",
            "--ref",
            &head,
            "--dry-run",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    let preview = read_result();
    // Every component is reported; only the changed one is planned.
    let statuses: Vec<_> = preview["data"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["id"].as_str().unwrap(), row["status"].as_str().unwrap()))
        .collect();
    assert_eq!(statuses.len(), 2, "{preview}");
    assert!(statuses.contains(&("alpha", "planned")), "{preview}");
    assert!(
        statuses.iter().any(|(_, status)| *status == "current"),
        "{preview}"
    );
    let planned = preview["data"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "alpha")
        .unwrap();
    assert!(
        planned["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning
                .as_str()
                .unwrap_or_default()
                .contains("remote version differs")),
        "{preview}"
    );
    let changed = homeboy(
        &home,
        &[
            "deploy",
            "site",
            "--outdated",
            "--ref",
            &head,
            "--confirm-dangerous",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    let result = read_result();
    let rows = result["data"]["results"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{result}");
    assert_eq!(rows[0]["id"], "alpha", "{result}");
    assert_eq!(rows[0]["status"], "deployed", "{result}");
    println!(
        "changed selection: alpha deployed; {}",
        String::from_utf8_lossy(&changed.stderr)
    );
    homeboy(
        &home,
        &[
            "deploy",
            "site",
            "--outdated",
            "--ref",
            &head,
            "--confirm-dangerous",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    let result = read_result();
    assert_eq!(
        result["data"]["results"].as_array().unwrap().len(),
        0,
        "{result}"
    );
    println!("second invocation: no components selected");
    let check = homeboy(
        &home,
        &[
            "deploy",
            "site",
            "--check",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    let result = read_result();
    for row in result["data"]["results"].as_array().unwrap() {
        assert_eq!(row["content_manifest"]["status"], "match", "{row}");
        assert_eq!(
            row["content_manifest"]["provenance"]["source"], "deployed-package-receipt",
            "{row}"
        );
    }
    assert!(!String::from_utf8_lossy(&check.stderr).contains("Verified release asset"));
    println!("project check: alpha and beta receipt digests match; no release download");

    // Same-version source updates must not disappear behind version equality.
    std::fs::write(
        source.join("alpha/main.php"),
        "<?php\n/* Version: 1.1.0 */\n// changed content\n",
    )
    .unwrap();
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-qm", "same version content update"]);
    let head = sha(&source);
    homeboy(
        &home,
        &[
            "deploy",
            "site",
            "--outdated",
            "--ref",
            &head,
            "--verify",
            "--confirm-dangerous",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    let result = read_result();
    assert_eq!(
        result["data"]["results"].as_array().unwrap().len(),
        1,
        "{result}"
    );
    assert_eq!(
        result["data"]["results"][0]["content_manifest"]["status"], "match",
        "{result}"
    );
    println!("same-version content update: alpha deployed and receipt-verified only");

    // Simulate a failed/partial apply without any SHA marker.
    std::fs::write(
        site.join("plugins/alpha/main.php"),
        "<?php\n/* Version: 1.1.0 */\n// partial apply\n",
    )
    .unwrap();
    homeboy(
        &home,
        &[
            "deploy",
            "site",
            "--outdated",
            "--ref",
            &head,
            "--verify",
            "--confirm-dangerous",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    let result = read_result();
    assert_eq!(
        result["data"]["results"].as_array().unwrap().len(),
        1,
        "{result}"
    );
    assert_eq!(
        result["data"]["results"][0]["content_manifest"]["status"], "match",
        "{result}"
    );
    println!("partial apply: alpha healed and receipt-verified without a recorded SHA");
}

/// A project-wide check reports a component whose deploy config cannot resolve
/// as `skip_reason: "misconfigured"` and exits non-zero, while the healthy
/// component is still checked. With every component misconfigured nothing is
/// compared, and the run still exits non-zero with a reason per row.
#[test]
fn check_reports_misconfigured_skip_reason_and_fails() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let site = temp.path().join("site");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&site).unwrap();
    let component_dir = |id: &str| {
        let dir = temp.path().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.php"), "<?php\n/* Version: 1.0.0 */\n").unwrap();
        std::fs::write(
            dir.join("homeboy.json"),
            serde_json::json!({
                "id": id,
                "remote_path": format!("plugins/{id}"),
                "build_artifact": format!("build/{id}.zip"),
                "version_targets": [{"file": "main.php", "pattern": "Version:\\s*([0-9.]+)"}],
            })
            .to_string(),
        )
        .unwrap();
        dir
    };
    let healthy = component_dir("healthy");
    let broken = component_dir("broken");
    homeboy(
        &home,
        &[
            "server",
            "create",
            "local",
            "--host",
            "localhost",
            "--user",
            "test",
        ],
    );
    homeboy(
        &home,
        &[
            "project",
            "create",
            "site",
            "--server-id",
            "local",
            "--base-path",
            site.to_str().unwrap(),
        ],
    );
    for dir in [&healthy, &broken] {
        homeboy(
            &home,
            &[
                "project",
                "components",
                "attach-path",
                "site",
                dir.to_str().unwrap(),
            ],
        );
    }
    std::fs::remove_dir_all(&broken).unwrap();

    let output = temp.path().join("check.json");
    let check = |expected_ids: &[&str]| -> serde_json::Value {
        let run = homeboy_unchecked(
            &home,
            &[
                "deploy",
                "site",
                "--check",
                "--output",
                output.to_str().unwrap(),
            ],
        );
        let result: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
        assert!(
            !run.status.success(),
            "a misconfigured component must fail the run: {result}"
        );
        let rows = result["data"]["results"].as_array().unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), expected_ids.len(), "{result}");
        for id in expected_ids {
            assert!(ids.contains(id), "{result}");
        }
        result
    };
    let row = |result: &serde_json::Value, id: &str| -> serde_json::Value {
        result["data"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .cloned()
            .unwrap()
    };

    let result = check(&["healthy", "broken"]);
    assert_eq!(row(&result, "healthy")["status"], "checked", "{result}");
    assert!(row(&result, "healthy")["skip_reason"].is_null(), "{result}");
    let skipped = row(&result, "broken");
    assert_eq!(skipped["status"], "skipped", "{result}");
    assert_eq!(skipped["skip_reason"], "misconfigured", "{result}");
    assert!(
        skipped["skip_detail"]
            .as_str()
            .unwrap()
            .contains("local_path"),
        "{result}"
    );

    std::fs::remove_dir_all(&healthy).unwrap();
    let result = check(&["healthy", "broken"]);
    for id in ["healthy", "broken"] {
        assert_eq!(row(&result, id)["status"], "skipped", "{result}");
        assert_eq!(row(&result, id)["skip_reason"], "misconfigured", "{result}");
    }

    // #14813 regression: `--outdated` with nothing resolvable fails loudly
    // instead of reading as "nothing to update".
    let outdated = homeboy_unchecked(&home, &["deploy", "site", "--outdated", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&outdated.stdout);
    assert!(!outdated.status.success(), "{stdout}");
    assert!(stdout.contains("nothing was compared"), "{stdout}");
}

#[test]
fn studio_deploy_uses_direct_install() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let source = temp.path().join("source");
    let site = temp.path().join("studio-site");
    let plugins = site.join("wp-content/plugins");
    let target = plugins.join("studio-fixture");
    let loader = site.join("wp-content/mu-plugins/99-studio-loader.php");
    let extension = home.join(".config/homeboy/extensions/wordpress");
    for dir in [&source, &target, loader.parent().unwrap(), &extension] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(&loader, "<?php\n").unwrap();
    // The host may run PHP-FPM: look for sockets under the fixture instead.
    let sockets = temp.path().join("php").display().to_string();
    let manifest = include_str!("../../extensions/wordpress/wordpress.json")
        .replace("/var/run/php", &sockets)
        .replace("/run/php", &sockets);
    std::fs::write(extension.join("wordpress.json"), manifest).unwrap();
    let installed = target.join("studio-fixture.php");
    let old = "<?php\n/* Plugin Name: Fixture\nVersion: 1.0.0 */\n";
    let new = "<?php\n/* Plugin Name: Fixture\nVersion: 2.0.0 */\n";
    std::fs::write(&installed, old).unwrap();
    std::fs::write(source.join("studio-fixture.php"), new).unwrap();
    std::fs::write(source.join(".gitignore"), "build/\n").unwrap();
    std::fs::write(
        source.join("homeboy.json"),
        serde_json::json!({
            "id": "studio-fixture",
            "remote_path": "wp-content/plugins/studio-fixture",
            "build_artifact": "build/studio-fixture.zip",
            "version_targets": [{"file": "studio-fixture.php", "pattern": "Version:\\s*([0-9.]+)"}],
            "scripts": {"build": ["mkdir -p build && git archive --format=zip --prefix=studio-fixture/ --output=build/studio-fixture.zip HEAD studio-fixture.php"]}
        }).to_string(),
    ).unwrap();
    git(&source, &["init", "-q"]);
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-qm", "plugin"]);
    git(&source, &["tag", "v2.0.0"]);
    let run = |args: &[&str], success: bool| {
        let output = Command::new(homeboy_bin())
            .args(args)
            .env("HOME", &home)
            .env("HOMEBOY_CONFIG_ROOT", home.join(".config/homeboy"))
            .env("HOMEBOY_DATA_DIR", home.join(".local/share/homeboy"))
            .env_remove("HOMEBOY_PHP_FPM_SOCKET")
            .env("HOMEBOY_NO_UPDATE_CHECK", "1")
            .env("HOMEBOY_STATUS", "1")
            .output()
            .unwrap();
        let diagnostic = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.status.success(),
            success,
            "homeboy {args:?}: {diagnostic}"
        );
        diagnostic
    };
    run(
        &[
            "server",
            "create",
            "local",
            "--host",
            "localhost",
            "--user",
            "test",
        ],
        true,
    );
    run(
        &[
            "project",
            "create",
            "studio-site",
            "--server-id",
            "local",
            "--base-path",
            site.to_str().unwrap(),
            "studio.test",
        ],
        true,
    );
    run(
        &[
            "project",
            "components",
            "attach-path",
            "studio-site",
            source.to_str().unwrap(),
        ],
        true,
    );

    let deploy = ["deploy", "studio-site", "studio-fixture", "--no-pull"];
    let mut dry_run = deploy.to_vec();
    dry_run.push("--dry-run");
    let preview = run(&dry_run, true);
    assert!(
        preview.contains("studio-fixture: direct directory install"),
        "{preview}"
    );
    assert!(!source.join("build").exists());
    assert_eq!(std::fs::read_to_string(&installed).unwrap(), old);
    assert_eq!(std::fs::read_dir(&plugins).unwrap().count(), 1);

    let applied = run(&deploy, true);
    assert!(
        applied.contains("studio-fixture: direct directory install"),
        "{applied}"
    );
    assert!(std::fs::symlink_metadata(&target).unwrap().is_dir());
    assert_eq!(std::fs::read_to_string(&installed).unwrap(), new);

    std::fs::remove_file(&loader).unwrap();
    let marker = target.join("local-marker");
    std::fs::write(&marker, "must survive a rejected deploy").unwrap();
    let preview = run(&dry_run, false);
    assert!(preview.contains("component `studio-fixture` in project `studio-site`: release layout precondition failed"), "{preview}");
    for diagnostic in [preview, run(&deploy, false)] {
        assert!(
            diagnostic.contains("no writable PHP-FPM socket found"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("release layout precondition failed"),
            "{diagnostic}"
        );
    }
    assert!(std::fs::symlink_metadata(&target).unwrap().is_dir());
    assert_eq!(std::fs::read_to_string(&installed).unwrap(), new);
    assert_eq!(std::fs::read_dir(&plugins).unwrap().count(), 1);
    assert!(marker.is_file());
}

fn homeboy(home: &Path, args: &[&str]) -> Output {
    let output = homeboy_unchecked(home, args);
    assert!(
        output.status.success(),
        "homeboy {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn homeboy_unchecked(home: &Path, args: &[&str]) -> Output {
    Command::new(homeboy_bin())
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("HOMEBOY_DATA_DIR")
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .env("HOMEBOY_STATUS", "1")
        .output()
        .expect("run homeboy")
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?} failed");
    output
}

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}
