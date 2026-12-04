//! Ordered integration review. The full batch is evaluated first; only a
//! failure triggers prefix bisection and verification of a proposed omission.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};

use homeboy_core::{component::Component, git, redaction::redact_string, Error, Result};
use homeboy_engine_primitives::command::{isolate_process_tree, wait_with_bounded_output};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Serialize)]
pub struct BatchReport {
    pub command: &'static str,
    pub schema: &'static str,
    pub component: String,
    pub target: String,
    pub base_sha: String,
    pub heads: Vec<PullHead>,
    pub status: &'static str,
    pub suspect_pr: Option<u64>,
    pub drop_pr: Option<u64>,
    pub probes: Vec<BatchProbe>,
}

#[derive(Clone, Serialize)]
pub struct PullHead {
    pub pr: u64,
    pub sha: String,
}

#[derive(Serialize)]
pub struct BatchProbe {
    pub prs: Vec<u64>,
    pub head_sha: String,
    pub outcome: ProbeOutcome,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProbeOutcome {
    Passed { gates: Vec<Value> },
    GateFailed { gates: Vec<Value> },
    MergeConflict { pr: u64, files: Vec<String> },
}

impl ProbeOutcome {
    fn passed(&self) -> bool {
        matches!(self, Self::Passed { .. })
    }
}

pub struct GateRun {
    pub passed: bool,
    pub evidence: Vec<Value>,
}

/// Fetch all refs together into a private repository so neither FETCH_HEAD nor
/// worktree registrations in the source repository are touched. Every probe
/// gets a fresh detached checkout of the same pinned base and PR commits.
pub fn run(
    component: &Component,
    remote: &str,
    target: Option<&str>,
    prs: &[u64],
    mut fallback_gates: impl FnMut(&Path) -> Result<GateRun>,
) -> Result<BatchReport> {
    // Hook callers can inherit Git overrides that redirect writes out of a
    // disposable checkout. Refuse those rather than operating on their index.
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
    ] {
        if std::env::var_os(key).is_some() {
            return Err(Error::validation_invalid_argument(
                "review batch",
                format!("unset {key} before starting a batch"),
                None,
                None,
            ));
        }
    }
    let mut unique = HashSet::new();
    if prs.is_empty() || prs.iter().any(|pr| *pr == 0 || !unique.insert(*pr)) {
        return Err(Error::validation_invalid_argument(
            "prs",
            "specify distinct positive PR numbers in merge order",
            None,
            None,
        ));
    }
    let target_ref = target.map_or_else(
        || "HEAD".to_owned(),
        |branch| format!("refs/heads/{branch}"),
    );
    let source = Path::new(&component.local_path);
    if target.is_some() {
        git::run_git(
            source,
            &["check-ref-format", &target_ref],
            "validate batch target branch",
        )?;
    }
    let prefix = git::run_git_trimmed(source, &["rev-parse", "--show-prefix"])?;
    let origin = git::run_git_trimmed(source, &["remote", "get-url", "--", remote])?;
    let source_root = git::get_git_root(&component.local_path)?;
    // A relative local remote URL is relative to the source repository, not
    // the scratch repository where the fetch will run.
    let local_remote = Path::new(&source_root).join(&origin);
    let origin = if local_remote.exists() {
        local_remote.to_string_lossy().into_owned()
    } else {
        origin
    };

    let scratch = tempfile::Builder::new()
        .prefix("homeboy-review-batch-")
        .tempdir()
        .map_err(|err| Error::internal_io(err.to_string(), None))?;
    let repo = scratch.path();
    git::run_git(
        repo,
        &["init", "--bare", "--quiet"],
        "initialize batch repository",
    )?;
    git::run_git(
        repo,
        &["remote", "add", "origin", &origin],
        "set batch remote",
    )?;
    git::run_git(
        repo,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "homeboy-blocked://review-batch",
        ],
        "disable pushes from the batch checkout",
    )?;
    let base_ref = "refs/homeboy/batch/base";
    let mut refspecs = vec![format!("{target_ref}:{base_ref}")];
    refspecs.extend(
        prs.iter()
            .map(|pr| format!("refs/pull/{pr}/head:refs/homeboy/batch/pr/{pr}")),
    );
    let mut args = vec![
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--",
        "origin",
    ];
    args.extend(refspecs.iter().map(String::as_str));
    let env = git::git_transport_env_for_remote(Some(&origin), &component.github);
    git::run_git_with_env(repo, &args, "fetch batch target and PR heads", &env)?;
    let base_sha = commit_sha(repo, base_ref)?;
    let heads = prs
        .iter()
        .map(|&pr| {
            Ok(PullHead {
                pr,
                sha: commit_sha(repo, &format!("refs/homeboy/batch/pr/{pr}"))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let mut gates = |path: &Path| {
        if component.default_verify_gates.is_empty() {
            fallback_gates(path)
        } else {
            run_declared_gates(&component.default_verify_gates, path, &base_sha)
        }
    };
    let mut probes = Vec::new();
    let mut probe = |heads: &[PullHead]| -> Result<bool> {
        let checkout = repo.join(format!("probe-{}", probes.len()));
        let row = run_probe(
            repo,
            &checkout,
            Path::new(&prefix),
            &base_sha,
            heads,
            &mut gates,
        )?;
        let passed = row.outcome.passed();
        probes.push(row);
        Ok(passed)
    };
    let mut suspect_pr = None;
    let mut drop_pr = None;
    let status = if probe(&heads)? {
        "passed"
    } else if !probe(&[])? {
        "base_failed"
    } else {
        // Bisect ordered prefixes (not independent halves), retaining the
        // earlier PRs a later change may interact with or depend on.
        let (mut good, mut bad) = (0, heads.len());
        while bad - good > 1 {
            let mid = good + (bad - good) / 2;
            if probe(&heads[..mid])? {
                good = mid;
            } else {
                bad = mid;
            }
        }
        let suspect = heads[bad - 1].pr;
        suspect_pr = Some(suspect);
        // A passing preceding prefix does not prove the remaining PRs work
        // without the suspect. Test the exact proposed batch before advising it.
        let remainder = heads
            .iter()
            .filter(|head| head.pr != suspect)
            .cloned()
            .collect::<Vec<_>>();
        if bad == heads.len() || probe(&remainder)? {
            drop_pr = Some(suspect);
        }
        "failed"
    };
    Ok(BatchReport {
        command: "review batch",
        schema: "homeboy/review-batch/v1",
        component: component.id.clone(),
        target: target_ref,
        base_sha,
        heads,
        status,
        suspect_pr,
        drop_pr,
        probes,
    })
}

fn run_probe(
    repo: &Path,
    checkout: &Path,
    prefix: &Path,
    base: &str,
    heads: &[PullHead],
    gates: &mut impl FnMut(&Path) -> Result<GateRun>,
) -> Result<BatchProbe> {
    let path = checkout.to_string_lossy();
    git::run_git(
        repo,
        &["worktree", "add", "--detach", "--quiet", &path, base],
        "create batch probe checkout",
    )?;
    let result: Result<BatchProbe> = (|| {
        let conflict = merge_heads(checkout, heads)?;
        let head_sha = commit_sha(checkout, "HEAD")?;
        let outcome = match conflict {
            Some(conflict) => conflict,
            None => {
                let GateRun { passed, evidence } = gates(&checkout.join(prefix))?;
                if passed {
                    ProbeOutcome::Passed { gates: evidence }
                } else {
                    ProbeOutcome::GateFailed { gates: evidence }
                }
            }
        };
        Ok(BatchProbe {
            prs: heads.iter().map(|head| head.pr).collect(),
            head_sha,
            outcome,
        })
    })();
    let removed = git::run_git(
        repo,
        &["worktree", "remove", "--force", &path],
        "remove batch probe checkout",
    );
    let row = result?;
    removed?;
    Ok(row)
}

fn merge_heads(checkout: &Path, heads: &[PullHead]) -> Result<Option<ProbeOutcome>> {
    for head in heads {
        let result = git::run_git(
            checkout,
            &[
                "-c",
                "user.name=Homeboy Review",
                "-c",
                "user.email=review@homeboy.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "rerere.enabled=false",
                "merge",
                "--no-ff",
                "--no-edit",
                "--no-gpg-sign",
                &head.sha,
            ],
            "merge batch PR head",
        );
        if let Err(error) = result {
            let files = git::run_git(
                checkout,
                &["diff", "--name-only", "--diff-filter=U", "-z"],
                "list batch merge conflicts",
            )?;
            if files.is_empty() {
                return Err(error);
            }
            return Ok(Some(ProbeOutcome::MergeConflict {
                pr: head.pr,
                files: files.split_terminator('\0').map(str::to_owned).collect(),
            }));
        }
    }
    Ok(None)
}

fn run_declared_gates(gates: &[String], path: &Path, base: &str) -> Result<GateRun> {
    let mut evidence = Vec::new();
    let mut passed = true;
    for gate in gates {
        let gate = gate.replace("__HOMEBOY_COOK_BASE_SHA__", base);
        if gate.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "default_verify_gates",
                "batch gate must not be empty",
                None,
                None,
            ));
        }
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(&gate)
            .current_dir(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate_process_tree(&mut command);
        let output = command
            .spawn()
            .and_then(|child| wait_with_bounded_output(child, 64 * 1024))
            .map_err(|err| {
                Error::internal_io(format!("failed to execute batch gate: {err}"), None)
            })?;
        let exit_code = output.status.code();
        if matches!(exit_code, None | Some(126 | 127)) {
            return Err(Error::internal_unexpected(format!(
                "batch gate could not execute: {}",
                redact_string(&String::from_utf8_lossy(&output.stderr))
            )));
        }
        passed &= output.status.success();
        evidence.push(json!({
            "command": redact_string(&gate),
            "exit_code": exit_code,
            "stdout": redact_string(&String::from_utf8_lossy(&output.stdout)),
            "stderr": redact_string(&String::from_utf8_lossy(&output.stderr)),
        }));
    }
    Ok(GateRun { passed, evidence })
}

fn commit_sha(repo: &Path, reference: &str) -> Result<String> {
    git::run_git_trimmed(
        repo,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )
}
