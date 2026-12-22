use super::super::AgentTaskPromotionStatus;
use super::*;

#[test]
fn adoption_recovers_staged_and_unstaged_candidate_trees_before_gating() {
    let _home = gate_home();
    for staged in [true, false] {
        let (temp, repo, base, candidate) = adopted_commit_repo();
        git(&repo, &["reset", "--soft", &base]);
        if !staged {
            git(&repo, &["reset"]);
        }
        let options = adopted_commit_options(
            &temp,
            &repo,
            base,
            candidate.clone(),
            VerifyGateOptions {
                verify: vec!["true".into()],
                ..Default::default()
            },
        );
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.clone()),
            ..Default::default()
        };
        let report = promote_with_provider(options, &mut provider).unwrap();
        assert_eq!(report.status, AgentTaskPromotionStatus::Applied);
        assert!(!provider.verify_calls.is_empty());
        assert_eq!(provider.verify_worktrees_clean, vec![true]);
        assert_eq!(git_head(&repo, "HEAD"), candidate);
    }
}

#[test]
fn adoption_accepts_exact_candidate_tree_on_another_head() {
    let (_temp, repo, _base, candidate) = adopted_commit_repo();
    // HEAD need not be the recorded task base: only the selected tree is
    // admitted, and both the live index and worktree must agree with it.
    std::fs::write(repo.join("other.txt"), "another head").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "another head"]);
    let head = git_head(&repo, "HEAD");
    git(&repo, &["read-tree", "--reset", "-u", &candidate]);
    assert!(
        super::super::committed_changes::recover_candidate_destination(
            &repo, &candidate, None, true,
        )
        .unwrap()
    );
    assert_eq!(git_head(&repo, "HEAD"), head);
    assert!(
        super::super::committed_changes::recover_candidate_destination(
            &repo, &candidate, None, false,
        )
        .unwrap()
    );
    assert_eq!(git_head(&repo, "HEAD"), candidate);
}

#[test]
fn recovery_preserves_unrelated_dirty_bytes_and_dry_runs() {
    let (temp, repo, base, candidate) = adopted_commit_repo();
    git(&repo, &["reset", "--soft", &base]);
    let recover = |dry_run| {
        super::super::committed_changes::recover_candidate_destination(
            &repo,
            &candidate,
            Some(&base),
            dry_run,
        )
        .unwrap()
    };
    assert!(recover(true));
    assert_eq!(git_head(&repo, "HEAD"), base);
    std::fs::write(repo.join("user.txt"), "keep me").unwrap();
    assert!(!recover(false));
    assert_eq!(git_head(&repo, "HEAD"), base);
    assert_eq!(
        std::fs::read_to_string(repo.join("user.txt")).unwrap(),
        "keep me"
    );
    drop(temp);
}

/// #20368: the candidate tree left uncommitted on its base is adopted by
/// `--candidate-ref`; unrelated bytes make the refusal name what is in the way.
#[test]
fn adoption_of_an_uncommitted_candidate_names_the_paths_that_block_it() {
    let _home = gate_home();
    let (temp, repo, base, candidate) = adopted_commit_repo();
    git(&repo, &["reset", "--mixed", &base]);
    std::fs::write(repo.join("extra.txt"), "unrelated\n").unwrap();
    let options = || {
        adopted_commit_options(
            &temp,
            &repo,
            base.clone(),
            candidate.clone(),
            VerifyGateOptions {
                verify: vec!["true".into()],
                ..Default::default()
            },
        )
    };
    let mut provider = FakePromotionWorkspaceProvider {
        workspace_path: Some(repo.clone()),
        ..Default::default()
    };
    let error = promote_with_provider(options(), &mut provider).unwrap_err();
    assert!(error.message.contains("extra.txt"), "{error}");
    assert!(!error.message.contains("lib.rs"), "{error}");
    assert_eq!(error.details["paths"], serde_json::json!(["extra.txt"]));
    assert_eq!(git_head(&repo, "HEAD"), base);
    assert_eq!(
        std::fs::read_to_string(repo.join("extra.txt")).unwrap(),
        "unrelated\n"
    );

    std::fs::remove_file(repo.join("extra.txt")).unwrap();
    let report = promote_with_provider(options(), &mut provider).unwrap();
    assert_eq!(report.status, AgentTaskPromotionStatus::Applied);
    assert_eq!(git_head(&repo, "HEAD"), candidate);
}

/// #20368: a destination restored to its clean base is fast-forwarded onto the
/// selected candidate; a HEAD that is not the recorded base is still refused.
#[test]
fn adoption_fast_forwards_a_clean_base_onto_the_candidate() {
    let _home = gate_home();
    let (temp, repo, base, candidate) = adopted_commit_repo();
    git(&repo, &["reset", "--hard", &base]);
    let options = |dry_run| {
        let mut options = adopted_commit_options(
            &temp,
            &repo,
            base.clone(),
            candidate.clone(),
            VerifyGateOptions {
                verify: vec!["true".into()],
                ..Default::default()
            },
        );
        options.dry_run = dry_run;
        options
    };
    let adopt = |dry_run| super::super::committed_changes::adopted_commit(&options(dry_run), None);
    assert!(adopt(true).unwrap().is_some());
    assert_eq!(git_head(&repo, "HEAD"), base);

    std::fs::write(repo.join("other.txt"), "another head\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "another head"]);
    let other = git_head(&repo, "HEAD");
    let error = adopt(false).err().expect("another HEAD is refused");
    assert!(error.message.contains("must equal"), "{error}");
    assert_eq!(git_head(&repo, "HEAD"), other);

    git(&repo, &["reset", "--hard", &base]);
    let mut provider = FakePromotionWorkspaceProvider {
        workspace_path: Some(repo.clone()),
        ..Default::default()
    };
    let report = promote_with_provider(options(false), &mut provider).unwrap();
    assert_eq!(report.status, AgentTaskPromotionStatus::Applied);
    assert_eq!(git_head(&repo, "HEAD"), candidate);
}
