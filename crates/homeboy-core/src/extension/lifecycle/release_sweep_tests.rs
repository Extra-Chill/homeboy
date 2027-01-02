use super::{
    install_with_revision,
    maintenance::update_all_at_release,
    read_source_revision,
    release_revision::{compare_to_target, guard_replacement},
    update::write_source_metadata,
};
use crate::{git, paths, test_support};
use homeboy_test_support::git::{commit_all, head, repo, run, GitFixture};
use std::{fs, path::Path};

fn git_commands(trace: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "start")
        .filter_map(|event| serde_json::from_value(event["argv"].clone()).ok())
        .collect()
}

fn history_fetches(commands: &[Vec<String>]) -> impl Iterator<Item = &[String]> {
    commands
        .iter()
        .filter(|args| {
            args.get(1).is_some_and(|arg| arg == "fetch")
                && args.iter().any(|arg| arg == "--filter=tree:0")
        })
        .map(Vec::as_slice)
}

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
        let commands = git_commands(&trace);
        let count = |arg: &str| {
            commands
                .iter()
                .filter(|argv| argv.iter().any(|a| a == arg))
                .count()
        };
        let fetches: Vec<_> = history_fetches(&commands).collect();
        let [fetch] = fetches.as_slice() else {
            panic!("expected one history fetch, got {fetches:?}");
        };
        assert!(fetch.iter().any(|arg| arg.starts_with("--shallow-since=")));
        for sha in [&old, &second, &target] {
            assert!(fetch
                .iter()
                .any(|arg| arg.split(':').next() == Some(sha.as_str())));
        }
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
        let commands = git_commands(&trace);
        assert!(!history_fetches(&commands)
            .flatten()
            .any(|arg| { arg.split(':').next() == Some(shortened) }));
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

#[test]
fn release_history_deepens_for_inconclusive_comparisons_and_refuses_downgrades() {
    test_support::with_isolated_home(|home| {
        let repo = repo();
        let path = repo.path();
        run(path, &["config", "uploadpack.allowFilter", "true"]);
        let commit = |message, date| {
            let output = GitFixture::new(path).execute_with_env(
                &["commit", "--allow-empty", "-m", message],
                &[("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)],
            );
            assert!(output.status.success(), "{output:?}");
            head(path)
        };
        let old_date = "2001-01-01T00:00:00Z";
        let recent_date = chrono::Utc::now().to_rfc3339();
        let oldest = commit("first old release", old_date);
        let old = commit("old release", old_date);
        let recent = commit("recent release", recent_date.as_str());
        let target = commit("new release", recent_date.as_str());
        run(path, &["switch", "-c", "side", &old]);
        let side = commit("diverged release", recent_date.as_str());
        let source = format!("file://{}", path.display());
        let trace = home.path().join("trace.jsonl");
        let _trace = test_support::EnvVarGuard::set("GIT_TRACE2_EVENT", &trace);

        // One revision is decided by the shallow graph; the divergent one
        // needs the full graph. Only the latter is requested again.
        let relations = compare_to_target(&source, &target, [&*recent, &*side]).unwrap();
        assert_eq!(*relations[recent.as_str()].as_ref().unwrap(), (true, false));
        assert_eq!(*relations[side.as_str()].as_ref().unwrap(), (false, false));
        let commands = git_commands(&trace);
        let fetches: Vec<_> = history_fetches(&commands).collect();
        assert_eq!(fetches.len(), 2, "{fetches:?}");
        assert!(fetches[0]
            .iter()
            .any(|arg| arg.starts_with("--shallow-since=")));
        assert!(fetches[1].iter().any(|arg| arg == "--unshallow"));
        assert!(!fetches[1].iter().any(|arg| arg.starts_with(&recent)));

        fs::write(&trace, "").unwrap();
        let relations = compare_to_target(&source, &target, [old.as_str()]).unwrap();
        assert_eq!(*relations[old.as_str()].as_ref().unwrap(), (true, false));
        assert_eq!(history_fetches(&git_commands(&trace)).count(), 2);

        // With only old tips, Git rejects the shallow-since fetch outright.
        fs::write(&trace, "").unwrap();
        let relations = compare_to_target(&source, &old, [oldest.as_str()]).unwrap();
        assert_eq!(*relations[oldest.as_str()].as_ref().unwrap(), (true, false));
        assert_eq!(history_fetches(&git_commands(&trace)).count(), 2);

        let installed = home.path().join("installed");
        fs::create_dir(&installed).unwrap();
        write_source_metadata(&installed, &source, Some(target));
        for (candidate, expected_fetches) in [(&recent, 1), (&old, 2)] {
            fs::write(&trace, "").unwrap();
            let error = guard_replacement(&installed, &source, Some(candidate)).unwrap_err();
            assert!(error.attributed_message().contains("Refusing to replace"));
            assert_eq!(
                history_fetches(&git_commands(&trace)).count(),
                expected_fetches
            );
        }
    });
}
