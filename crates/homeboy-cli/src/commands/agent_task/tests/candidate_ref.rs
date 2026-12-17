use super::support::*;

#[test]
fn agent_task_status_distinguishes_detached_candidate_from_branch_ancestry() {
    with_isolated_home(|_| {
        let temp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(temp.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.test"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/repo.git",
        ]);
        std::fs::write(temp.path().join("file"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        std::fs::write(temp.path().join("file"), "candidate\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "candidate"]);
        let sha = git(&["rev-parse", "HEAD"]);
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        git(&["reset", "--soft", &base]);
        let run_id = "candidate-ref-attempt";
        let cook_id = "candidate-ref-cook";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_id"] = json!(cook_id);
        })
        .unwrap();
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "status": "applied",
                "target": {"path": temp.path(), "branch": "main"},
                "candidate": {"base_sha": base, "candidate_sha": sha, "tree_sha": tree},
            }),
        )
        .unwrap();
        let read_status = || {
            status(StatusArgs {
                run_id: run_id.into(),
                exact: true,
                ..Default::default()
            })
            .unwrap()
            .0
        };
        let render = |value: &serde_json::Value| {
            use crate::commands::agent_task_summary::{
                render_agent_task_summary, AgentTaskSummaryKind,
            };
            render_agent_task_summary(AgentTaskSummaryKind::Status, value).unwrap()
        };
        let value = read_status();
        let reference = value["candidate_ref"].as_str().unwrap();
        assert_eq!(reference, "refs/homeboy/candidates/candidate-ref-cook");
        assert_eq!(value["candidate_sha"], sha);
        let observation = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
        let shown = crate::commands::runs::show_run_in_store(&observation, run_id)
            .unwrap()
            .0;
        let shown = serde_json::to_value(shown).unwrap();
        assert_eq!(shown["payload"]["run"]["candidate_ref"], reference);
        assert_eq!(shown["payload"]["run"]["candidate_sha"], sha);
        // The ref is the candidate re-authored as a publication commit (#18118):
        // same tree and parent, but its own title and timestamp, so its SHA is
        // not the staged candidate's SHA.
        assert_eq!(git(&["rev-parse", &format!("{reference}^{{tree}}")]), tree);
        assert_eq!(git(&["rev-parse", &format!("{reference}^")]), base);
        assert_eq!(
            git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>", reference]),
            "Test <test@example.test>|Test <test@example.test>"
        );
        // Without a publication title the candidate keeps its own subject (#18129).
        assert_eq!(git(&["log", "-1", "--format=%s", reference]), "candidate");
        assert_eq!(
            git(&["rev-parse", &format!("{reference}^{{tree}}")]),
            git(&["write-tree"])
        );
        assert_eq!(git(&["rev-parse", "HEAD"]), base);
        let pinned = git(&["rev-parse", reference]);
        assert_eq!(value["candidate"]["state"], "detached_ref");
        let text = render(&value);
        assert!(
            text.contains(&format!(
                "Candidate: detached ref {reference} ({pinned}), not on main\n"
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!("merge --ff-only --no-overwrite-ignore {pinned}")),
            "{text}"
        );
        let checkout = temp.path().join("checkout");
        git(&["worktree", "add", checkout.to_str().unwrap(), reference]);
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty());

        git(&["merge", "--ff-only", &pinned]);
        git(&["commit", "--allow-empty", "-m", "ahead of candidate"]);
        assert!(render(&read_status()).contains("Candidate: applied\n"));
        git(&["reset", "--hard", &base]);
        git(&["commit", "--allow-empty", "-m", "diverged"]);
        let text = render(&read_status());
        assert!(text.contains(&format!("cherry-pick {pinned}")), "{text}");
        assert!(!text.contains("Candidate: applied\n"), "{text}");
    });
}
