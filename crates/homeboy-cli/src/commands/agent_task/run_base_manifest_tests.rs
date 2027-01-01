use super::{cook, declare_preview_fixture_capacity, preview_cook};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

struct Fixture {
    _root: tempfile::TempDir,
    primary: PathBuf,
    _remote: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let (_root, primary) = crate::test_support::shared_committed_git_repo_fixture("primary");
        let _remote = tempfile::tempdir().unwrap();
        git(_remote.path(), &["init", "--bare", "-q"]);
        git(
            &primary,
            &["remote", "add", "origin", _remote.path().to_str().unwrap()],
        );
        Self {
            _root,
            primary,
            _remote,
        }
    }

    fn manifest(&self, dir: &str, content: Value) {
        let path = self.primary.join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("homeboy.json"), content.to_string()).unwrap();
    }

    fn register(&self, dir: &str, mut component: Value) {
        component["local_path"] = json!(self.primary.join(dir));
        homeboy::core::component::write_standalone_component_config(
            &serde_json::from_value(component).unwrap(),
        )
        .unwrap();
    }

    fn publish_base(&self) -> String {
        git(&self.primary, &["add", "."]);
        git(
            &self.primary,
            &["commit", "--allow-empty", "-m", "base contract"],
        );
        git(&self.primary, &["push", "-u", "origin", "main"]);
        git(&self.primary, &["rev-parse", "HEAD"])
    }

    fn preview(&self, extra: &[&str]) -> Value {
        let _capacity = declare_preview_fixture_capacity(self._root.path());
        let mut argv = vec![
            "homeboy",
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--preview",
            "--backend",
            "fixture",
            "--repo",
            "fixture",
            "--base",
            "main",
            "--head",
            "task",
            "--prompt",
            "implement",
            "--no-finalize",
        ];
        argv.extend_from_slice(extra);
        let (report, code) = preview_cook(cook(&argv), None).unwrap();
        assert_eq!(code, 0, "{report}");
        report["resolved"]["gates"].clone()
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    homeboy::core::test_support::git_fixture_output(path, args)
}

fn commands(gates: &Value) -> Vec<&str> {
    gates["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|gate| gate["command"].as_str())
        .collect()
}

#[test]
fn cook_gates_follow_the_manifest_at_the_base_commit() {
    crate::test_support::with_isolated_home(|_| {
        let f = Fixture::new();
        f.manifest(
            "",
            json!({"id":"fixture", "default_verify_gates":["echo old"]}),
        );
        let extension = homeboy::core::paths::extension("base-extension").unwrap();
        std::fs::create_dir_all(&extension).unwrap();
        std::fs::write(
            extension.join("base-extension.json"),
            json!({"name":"Base lint", "version":"1.0.0", "lint":{"extension_script":"lint.sh"}})
                .to_string(),
        )
        .unwrap();
        std::fs::write(extension.join("lint.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        let old = f.publish_base();
        f.register("", json!({"id":"fixture", "default_verify_gates":["echo old"], "extensions":{"stale-extension":{}}, "agent_task":{"gate_timeout_seconds":300}}));
        f.manifest("", json!({"id":"fixture", "default_verify_gates":["echo base"], "default_verify_gates_cover":["package"], "extensions":{"base-extension":{}}, "agent_task":{"gate_timeout_seconds":600}}));
        f.manifest(
            "package",
            json!({"id":"package", "scripts":{"test":["true"]}}),
        );
        let base = f.publish_base();
        git(&f.primary, &["reset", "--hard", &old]);
        std::fs::create_dir(f.primary.join("package")).unwrap();
        f.register(
            "package",
            json!({"id":"package", "scripts":{"test":["true"]}}),
        );
        let gates = f.preview(&[]);
        let commands = commands(&gates);
        assert_eq!(commands.len(), 2, "{gates}");
        assert!(
            commands[0].contains("review lint fixture --path ."),
            "{gates}"
        );
        assert!(!commands[0].contains("stale-extension"), "{gates}");
        assert_eq!(commands[1], "echo base");
        assert_eq!(gates["timeout_seconds"], 600);
        assert_eq!(gates["component_sources"]["fixture"]["commit"], base);
        assert!(gates["skipped_tests"]
            .to_string()
            .contains("covered by `fixture`"));
        assert_eq!(git(&f.primary, &["rev-parse", "HEAD"]), old);
        assert!(git(&f.primary, &["status", "--porcelain"]).is_empty());
    });
}

#[test]
fn uncommitted_manifest_edits_do_not_change_cook_gates() {
    crate::test_support::with_isolated_home(|_| {
        let f = Fixture::new();
        f.register(
            "",
            json!({"id":"fixture", "agent_task":{"gate_timeout_seconds":300}}),
        );
        f.manifest("", json!({"id":"fixture", "default_verify_gates":["echo base"], "agent_task":{"gate_timeout_seconds":600}}));
        f.publish_base();
        let clean = f.preview(&[]);
        f.manifest("", json!({"id":"fixture", "default_verify_gates":["echo dirty"], "scripts":{"lint":["false"]}, "agent_task":{"gate_timeout_seconds":900}}));
        assert_eq!(f.preview(&[]), clean);
        assert_eq!(
            git(&f.primary, &["status", "--porcelain"]),
            "M homeboy.json"
        );
        let explicit = f.preview(&["--verify", "echo caller", "--gate-timeout-seconds", "120"]);
        assert_eq!(commands(&explicit), ["echo caller"]);
        assert_eq!(explicit["timeout_seconds"], 120);
    });
}

#[test]
fn a_sibling_component_uses_its_manifest_at_the_base_commit() {
    crate::test_support::with_isolated_home(|_| {
        let f = Fixture::new();
        f.register("", json!({"id":"fixture"}));
        f.manifest("", json!({"id":"fixture"}));
        f.manifest("package", json!({"id":"package", "default_verify_gates":["echo sibling-base"], "scripts":{"test":["true"],"lint":["true"]}}));
        f.register("package", json!({"id":"package", "default_verify_gates":["echo stale"], "scripts":{"test":["true"]}}));
        let base = f.publish_base();
        let gates = f.preview(&["--verify", "echo caller"]);
        let commands = commands(&gates);
        assert!(
            commands
                .iter()
                .any(|gate| gate.contains("review lint package --path package")),
            "{gates}"
        );
        assert!(
            commands
                .iter()
                .any(|gate| gate.contains("cd package && echo sibling-base")),
            "{gates}"
        );
        assert!(
            !commands.iter().any(|gate| gate.contains("stale")),
            "{gates}"
        );
        assert_eq!(gates["component_sources"]["package"]["commit"], base);
    });
}

#[test]
fn a_base_without_a_manifest_keeps_the_registered_component() {
    crate::test_support::with_isolated_home(|_| {
        let f = Fixture::new();
        f.register("", json!({"id":"fixture", "default_verify_gates":["echo registered"], "agent_task":{"gate_timeout_seconds":300}}));
        f.publish_base();
        let gates = f.preview(&[]);
        assert_eq!(commands(&gates), ["echo registered"]);
        assert_eq!(gates["timeout_seconds"], 300);
        assert_eq!(
            gates["component_sources"]["fixture"]["source"],
            "registration"
        );
    });
}
