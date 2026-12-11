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

#[test]
fn studio_deploy_preconditions() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let site = temp.path().join("site");
    std::fs::create_dir_all(&site).unwrap();
    let extension = home.join(".config/homeboy/extensions/wordpress");
    std::fs::create_dir_all(&extension).unwrap();
    std::fs::write(
        extension.join("wordpress.json"),
        include_str!("../../extensions/wordpress/wordpress.json"),
    )
    .unwrap();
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
    for (project, cli) in [("sandbox", "studio wp"), ("fpm", "wp")] {
        homeboy(
            &home,
            &[
                "project",
                "create",
                project,
                "--server-id",
                "local",
                "--base-path",
                site.to_str().unwrap(),
            ],
        );
        homeboy(
            &home,
            &[
                "project",
                "set",
                project,
                "--json",
                &serde_json::json!({"cli_path": cli}).to_string(),
            ],
        );
    }
    for (id, path) in [
        ("plugin", Some("wp-content/plugins/plugin")),
        ("unplaced", None),
    ] {
        let source = temp.path().join(id);
        std::fs::create_dir(&source).unwrap();
        std::fs::write(
            source.join("homeboy.json"),
            serde_json::json!({
                "id": id, "remote_path": path.unwrap_or_default(), "build_artifact": format!("{id}.zip"),
                "scripts": {"build": ["zip -q plugin.zip plugin/plugin.php"]},
                "version_targets": [{"file":"plugin.php", "pattern":"Version:\\s*([0-9.]+)"}]
            })
            .to_string(),
        )
        .unwrap();
        let php = "<?php\n/* Plugin Name: Fixture\nVersion: 1.0.0 */\n";
        std::fs::write(source.join("plugin.php"), php).unwrap();
        if id == "plugin" {
            std::fs::create_dir(source.join("plugin")).unwrap();
            std::fs::write(source.join("plugin/plugin.php"), php).unwrap();
            git(&source, &["init", "-q"]);
            git(&source, &["add", "-A"]);
            git(&source, &["commit", "-qm", "plugin"]);
            git(&source, &["tag", "v1.0.0"]);
        }
        for project in ["sandbox", "fpm"] {
            homeboy(
                &home,
                &[
                    "project",
                    "components",
                    "attach-path",
                    project,
                    source.to_str().unwrap(),
                ],
            );
        }
    }
    let show = homeboy(&home, &["project", "show", "sandbox"]);
    let data = cli_json(&show);
    assert_eq!(
        data["data"]["component_readiness"]["plugin"]["deploy_ready"], true,
        "{data}"
    );
    assert_eq!(
        data["data"]["component_readiness"]["unplaced"]["deploy_ready"], false,
        "{data}"
    );

    let preview = homeboy(
        &home,
        &["deploy", "sandbox", "plugin", "--no-pull", "--dry-run"],
    );
    let data = cli_json(&preview);
    assert_eq!(data["data"]["results"][0]["status"], "planned", "{data}");
    let preview_stderr = String::from_utf8_lossy(&preview.stderr);
    let route = preview_stderr
        .lines()
        .find(|line| line.contains("plugin: direct directory install"));
    assert!(route.is_some(), "{preview_stderr}");
    println!(
        "homeboy deploy sandbox plugin --no-pull --dry-run\n{}",
        route.unwrap()
    );
    assert!(!site.join("wp-content").exists());
    let rejected = homeboy_command(&home, &["deploy", "fpm", "--all", "--no-pull", "--dry-run"])
        .env("HOMEBOY_PHP_FPM_SOCKET", temp.path().join("absent.sock"))
        .output()
        .unwrap();
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(!rejected.status.success(), "{diagnostic}");
    assert!(diagnostic.contains("component `unplaced` in project `fpm` has no remote_path (set it with: homeboy project set"), "{diagnostic}");
    assert!(
        diagnostic
            .contains("component `plugin` in project `fpm`: release layout precondition failed"),
        "{diagnostic}"
    );
    assert!(!site.join("wp-content").exists());

    let deployed = homeboy(&home, &["deploy", "sandbox", "plugin", "--no-pull"]);
    let data = cli_json(&deployed);
    assert_eq!(data["data"]["results"][0]["status"], "deployed", "{data}");
    let target = site.join("wp-content/plugins/plugin");
    assert!(target.is_dir() && !target.is_symlink());
    println!("homeboy deploy sandbox plugin --no-pull → deployed (directory, not a symlink)");
    println!(
        "homeboy deploy fpm --all --no-pull --dry-run\n{}",
        cli_json(&rejected)["diagnostics"]["details"]["problem"]
            .as_str()
            .unwrap()
    );

    for flags in [&["--check"][..], &["--outdated", "--check"][..]] {
        let mut args = vec!["deploy", "fpm"];
        args.extend_from_slice(flags);
        let checked = homeboy_command(&home, &args)
            .env_remove("HOMEBOY_STATUS")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&checked.stderr);
        assert!(checked.status.success(), "{stderr}");
        let lines: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("deploy check:"))
            .collect();
        assert_eq!(lines.len(), 2, "{stderr}");
        for id in ["plugin", "unplaced"] {
            assert!(
                lines.iter().any(|line| line
                    .strip_prefix(&format!("deploy check: {id} checked ("))
                    .and_then(|s| s.strip_suffix(" ms)"))
                    .is_some_and(|ms| ms.parse::<u64>().is_ok())),
                "{stderr}"
            );
        }
        println!("homeboy {}\n{}", args.join(" "), lines.join("\n"));
    }
}

fn cli_json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn homeboy_command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(homeboy_bin());
    command
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("HOMEBOY_DATA_DIR")
        .env_remove("HOMEBOY_CONFIG_ROOT")
        .env_remove("HOMEBOY_PHP_FPM_SOCKET")
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .env("HOMEBOY_STATUS", "1");
    command
}

fn homeboy(home: &Path, args: &[&str]) -> Output {
    let output = homeboy_command(home, args).output().expect("run homeboy");
    assert!(
        output.status.success(),
        "homeboy {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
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
