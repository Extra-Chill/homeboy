//! Apply recorded findings in a clean, disposable candidate checkout. Gate
//! verification belongs to the caller; an error invalidates the whole checkout.

use std::collections::BTreeSet;
use std::time::Instant;

use homeboy_core::engine::run_dir::RunDir;
use homeboy_core::finding::HomeboyFinding;
use homeboy_core::validation_progress::ValidationProgressRecorder;
use homeboy_core::{git, Error, Result};

use super::fix::{
    enforce_write_ownership, remaining_budget, run_fix_phase, LintFixRequest, LintFixRun,
};
use super::fix_scope::{
    normalize_finding_file, reject_unsafe_lint_autofix_changes, release_owned_file_paths,
};
use super::{build_lint_runner, resolve_lint_command, LintRunnerRequest};

pub fn apply_recorded_lint_findings(
    request: &LintFixRequest,
    findings: &[HomeboyFinding],
) -> Result<LintFixRun> {
    let root = &request.root;
    enforce_write_ownership(root, false)?;
    let repo = git::repo_root(root).ok_or_else(|| invalid("Expected a candidate Git checkout"))?;
    let prefix = root
        .strip_prefix(&repo)
        .map_err(|_| invalid("Component is not in the candidate checkout"))?;
    let repo_str = repo.to_string_lossy();
    if !git::get_dirty_files(&repo_str)?.is_empty() {
        return Err(invalid(
            "Recorded lint fixes require a clean candidate checkout",
        ));
    }
    let base = request
        .changed_since
        .as_deref()
        .ok_or_else(|| invalid("Recorded lint fixes require a candidate base"))?;
    let scope: BTreeSet<_> = git::get_committed_changes_between(&repo_str, base, "HEAD")?
        .lintable_paths()
        .into_iter()
        .collect();
    let lint_scope = crate::component::resolve_component_scope_at(
        &request.component,
        crate::component::ScopeCommand::Lint,
        root,
    );
    let release_owned = release_owned_file_paths(&request.component);
    let extension = resolve_lint_command(&request.component)?;
    let manifest = crate::extension::catalog::load_extension(&extension.extension_id)?;
    let steps = manifest
        .lint
        .ok_or_else(|| invalid("No recorded lint fixer declared"))?
        .recorded_fix_steps;
    let mut routes = BTreeSet::new();
    let mut allowed_files = BTreeSet::new();
    for finding in findings {
        let step = steps
            .get(&finding.tool)
            .filter(|step| !step.is_empty())
            .ok_or_else(|| invalid(format!("No recorded lint fixer for {}", finding.tool)))?;
        let file = finding
            .location
            .file
            .as_deref()
            .and_then(|file| normalize_finding_file(root, file))
            .ok_or_else(|| invalid("Recorded lint finding has no component-relative file"))?;
        let repo_file = prefix.join(&file).to_string_lossy().into_owned();
        let path = root.join(&file);
        if finding.fix.fixable != Some(true)
            || !scope.contains(&repo_file)
            || lint_scope.excludes_path(root, &file)
            || release_owned.contains(&file)
            || !path.is_file()
            || path.canonicalize().ok().as_ref() != Some(&path)
        {
            return Err(invalid(format!(
                "Recorded lint finding cannot be fixed in scope: {file}"
            )));
        }
        allowed_files.insert(repo_file);
        routes.insert((file, step));
    }
    if routes.is_empty() {
        return Ok(LintFixRun::default());
    }
    let run_dir = RunDir::create()?;
    let mut progress = ValidationProgressRecorder::new(&run_dir, None, Vec::new())?;
    let started = Instant::now();
    for (file, step) in &routes {
        let runner = build_lint_runner(LintRunnerRequest {
            component: &request.component,
            path_override: None,
            settings: &request.settings,
            summary: request.summary,
            file: Some(file),
            glob: None,
            errors_only: false,
            sniffs: None,
            exclude_sniffs: None,
            category: None,
            step: Some(step),
            changed_files: None,
            run_dir: &run_dir,
        })?
        .env("HOMEBOY_FIX_ONLY", "1")
        .env("HOMEBOY_RECORDED_FIX", "1");
        let phase = format!("recorded lint fixer {step}");
        let index = progress.append(phase.clone(), file.clone())?;
        let exit = run_fix_phase(
            &mut progress,
            index,
            &phase,
            runner,
            &run_dir,
            remaining_budget(started, &phase)?,
        )?;
        if exit != 0 {
            return Err(invalid(format!("{phase} failed for {file} (exit {exit})")));
        }
    }
    let changed = git::get_dirty_files(&repo_str)?;
    if changed.iter().any(|file| !allowed_files.contains(file)) {
        return Err(invalid(
            "Recorded lint fixer edited a file outside the findings",
        ));
    }
    reject_unsafe_lint_autofix_changes(&repo, &changed, Some("HEAD"))?;
    run_dir.finish(true);
    Ok(LintFixRun {
        applied: !changed.is_empty(),
        files_modified: changed.len(),
        changed_files: changed,
        ..Default::default()
    })
}

fn invalid(message: impl Into<String>) -> Error {
    Error::validation_invalid_argument("recorded-findings", message.into(), None, None)
}
