use super::{install_with_revision, maintenance::update_all_at_release, read_source_revision};
use crate::{git, paths, test_support};
use homeboy_test_support::git::{commit_all, repo, run};
use std::fs;

#[test]
fn release_sweep_batches_git_and_isolates_bad_installed_revisions() {
    test_support::with_isolated_home(|home| {
        let repo = repo();
        let root = repo.path().join("extensions");
        let ids = [
            "same",
            "changed",
            "local-edit",
            "missing",
            "short",
            "pinned",
        ];
        for id in ids {
            let dir = root.join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("{id}.json")), format!(
                r#"{{"name":"{id}","version":"1.0.0","executable":{{"runtime":{{"setup_command":"printf setup >> setup-count.txt"}}}}}}"#
            )).unwrap();
            fs::write(dir.join("script.txt"), "original").unwrap();
        }
        fs::create_dir(root.join("shared")).unwrap();
        fs::write(root.join("shared/helper"), "old helper").unwrap();
        fs::write(
            root.join("homeboy-extension-root.json"),
            r#"{"shared_assets":["shared"]}"#,
        )
        .unwrap();
        commit_all(repo.path(), "first release");
        let old = git::head_sha(repo.path()).unwrap();
        run(repo.path(), &["tag", "v1.0.0"]);
        run(
            repo.path(),
            &["commit", "--allow-empty", "-m", "second release"],
        );
        let second = git::head_sha(repo.path()).unwrap();
        run(repo.path(), &["tag", "v1.0.1"]);
        let url = "https://github.com/Extra-Chill/homeboy";
        let config = home.path().join("fixture.gitconfig");
        fs::write(
            &config,
            format!(
                "[url \"file://{}\"]\n\tinsteadOf = {url}\n",
                repo.path().display()
            ),
        )
        .unwrap();
        let _config = test_support::EnvVarGuard::set("GIT_CONFIG_GLOBAL", &config);
        for id in ids {
            let pin = match id {
                "pinned" => "v1.0.0",
                "changed" => &second,
                _ => &old,
            };
            install_with_revision(url, Some(id), Some(pin)).unwrap();
        }
        fs::write(
            paths::extension("same").unwrap().join("setup-count.txt"),
            "kept",
        )
        .unwrap();
        fs::write(
            paths::extension("local-edit").unwrap().join("script.txt"),
            "edited",
        )
        .unwrap();
        fs::write(root.join("changed/script.txt"), "new").unwrap();
        commit_all(repo.path(), "one extension changed");
        let target = git::head_sha(repo.path()).unwrap();
        let trace = home.path().join("trace.jsonl");
        let _trace = test_support::EnvVarGuard::set("GIT_TRACE2_EVENT", &trace);
        let update = |target: &str| {
            update_all_at_release(false, Some(target), true, |_, _, _| Ok(())).unwrap()
        };
        let result = update(&target);
        assert_eq!(result.updated.len(), 5, "{result:?}");
        assert_eq!(result.skipped, ["pinned"]);
        let commands: Vec<Vec<String>> = fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["event"] == "start")
            .filter_map(|event| serde_json::from_value(event["argv"].clone()).ok())
            .collect();
        let count = |arg: &str| {
            commands
                .iter()
                .filter(|argv| argv.iter().any(|a| a == arg))
                .count()
        };
        assert_eq!(count("--filter=tree:0"), 1);
        assert!(commands
            .iter()
            .any(|args| args.contains(&old) && args.contains(&second) && args.contains(&target)));
        assert_eq!(count("ls-remote"), 1);
        assert_eq!(count("checkout"), 1);
        let read = |id, path| fs::read_to_string(paths::extension(id).unwrap().join(path)).unwrap();
        assert_eq!(read("same", "setup-count.txt"), "kept");
        assert_eq!(read("changed", "setup-count.txt"), "setup");
        assert_eq!(read("changed", "script.txt"), "new");
        assert_eq!(read("local-edit", "script.txt"), "original");
        assert_eq!(
            read_source_revision("same").as_deref(),
            Some(target.as_str())
        );

        fs::write(&trace, "").unwrap();
        assert_eq!(update(&target).updated.len(), 5);
        assert!(!fs::read_to_string(&trace)
            .unwrap()
            .contains("--filter=tree:0"));

        let missing = "1".repeat(old.len());
        let shortened = &old[..8];
        for (id, revision) in [("missing", missing.as_str()), ("short", shortened)] {
            fs::write(
                paths::extension(id).unwrap().join(".source-revision"),
                revision,
            )
            .unwrap();
        }
        fs::write(root.join("shared/helper"), "new helper").unwrap();
        commit_all(repo.path(), "shared asset changed");
        let target = git::head_sha(repo.path()).unwrap();
        fs::write(&trace, "").unwrap();
        let result = update(&target);
        assert_eq!(result.updated.len(), 3, "{result:?}");
        assert_eq!(read("same", "setup-count.txt"), "setup");
        assert_eq!(
            fs::read_to_string(paths::extensions().unwrap().join("shared/helper")).unwrap(),
            "new helper"
        );
        let git_log = fs::read_to_string(&trace).unwrap();
        assert!(!git_log
            .lines()
            .any(|line| line.contains("\"fetch\"") && line.contains(&format!("\"{shortened}\""))));
        for (id, revision) in [("missing", missing.as_str()), ("short", shortened)] {
            let skip = result
                .skipped_details
                .iter()
                .find(|entry| entry.extension_id == id)
                .unwrap();
            assert!(skip.reason.contains(revision), "{skip:?}");
            assert_eq!(read_source_revision(id).as_deref(), Some(revision));
        }
    });
}
