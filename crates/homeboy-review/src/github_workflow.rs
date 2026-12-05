//! Local projection of the static subset of GitHub Actions PR workflows.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use homeboy_core::{git, Error, Result};
use serde::Serialize;
use serde_yaml_ng::Value;

#[derive(Serialize)]
pub struct WorkflowPlan {
    pub base_ref: String,
    pub changed_files: Vec<String>,
    pub commands: Vec<WorkflowCommand>,
    pub skipped: Vec<WorkflowSkip>,
}

#[derive(Clone, Serialize)]
pub struct WorkflowSource {
    pub workflow: String,
    pub job: Option<String>,
    pub step: Option<usize>,
}

#[derive(Serialize)]
pub struct WorkflowSkip {
    pub source: WorkflowSource,
    pub reason: String,
}

#[derive(Serialize)]
pub struct WorkflowCommand {
    pub source: WorkflowSource,
    /// Directory relative to the repository root.
    pub working_directory: PathBuf,
    pub env: BTreeMap<String, String>,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    Shell { run: String, shell: String },
    Homeboy { argv: Vec<String> },
}

/// `None` means there are no applicable workflow definitions to derive from.
/// An empty plan means PR workflows were found but no command could be selected.
pub fn plan(
    root: &Path,
    component: &str,
    base: Option<&str>,
    files: Option<Vec<String>>,
    include_run_steps: bool,
) -> Result<Option<WorkflowPlan>> {
    let dir = root.join(".github/workflows");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error(&dir, &err)),
    };
    let mut workflows = Vec::new();
    let mut skipped = Vec::new();
    let mut paths = entries
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|err| io_error(&dir, &err))?;
    paths.sort();
    for path in paths {
        if !matches!(
            path.extension().and_then(|x| x.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let source = WorkflowSource {
            workflow: path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string(),
            job: None,
            step: None,
        };
        let raw = std::fs::read_to_string(&path).map_err(|err| io_error(&path, &err))?;
        match serde_yaml_ng::from_str::<Value>(&raw) {
            Ok(workflow) if pull_request(&workflow).is_some() => {
                if include_run_steps || contains_homeboy_action(&workflow) {
                    workflows.push((source, workflow));
                }
            }
            Ok(_) => {}
            Err(err) if include_run_steps => skip(
                &mut skipped,
                &source,
                format!("invalid workflow YAML: {err}"),
            ),
            Err(_) => {}
        }
    }
    if workflows.is_empty() && skipped.is_empty() {
        return Ok(None);
    }
    let base = base.map(str::to_owned).or_else(|| default_base(root));
    let diff_base = base.as_deref().unwrap_or_else(|| fallback_diff_base(root));
    let changed_files = match files {
        Some(files) => files,
        None => changed_paths(root, diff_base)?,
    };
    let mut plan = WorkflowPlan {
        base_ref: diff_base.to_owned(),
        changed_files,
        commands: Vec::new(),
        skipped,
    };
    for (source, workflow) in workflows {
        add_workflow(
            &mut plan,
            &source,
            &workflow,
            (root, component, base.as_deref()),
            include_run_steps,
        );
    }
    Ok(Some(plan))
}

fn io_error(path: &Path, error: &std::io::Error) -> Error {
    Error::from_io_error(error, Some(path.display().to_string()))
}

fn default_base(root: &Path) -> Option<String> {
    git::default_remote_branch(root).or_else(|| {
        ["main", "trunk", "master"]
            .into_iter()
            .find(|branch| {
                git::run_git_output(
                    root,
                    &[
                        "show-ref",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{branch}"),
                    ],
                    "resolve workflow base",
                )
                .is_ok_and(|output| output.status.success())
            })
            .map(str::to_owned)
    })
}

fn fallback_diff_base(root: &Path) -> &'static str {
    // A detached gate checkout need not have any remote-tracking refs.
    if git::run_git_output(
        root,
        &["rev-parse", "--verify", "HEAD^"],
        "resolve workflow base",
    )
    .is_ok_and(|output| output.status.success())
    {
        "HEAD^"
    } else {
        "HEAD"
    }
}

// Workflow filters care about deletions and both sides of renames, unlike
// Homeboy's lintable-file diff. Compare the worktree with the PR merge base.
fn changed_paths(root: &Path, base: &str) -> Result<Vec<String>> {
    let merge_base = git::resolve_merge_base(&root.to_string_lossy(), base)?;
    let commands: [&[&str]; 2] = [
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            &merge_base,
            "--",
        ],
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ];
    let mut files = Vec::new();
    for args in commands {
        let output = git::run_git_output(root, args, "resolve workflow changed paths")?;
        if !output.status.success() {
            return Err(Error::git_command_failed(
                String::from_utf8_lossy(&output.stderr).trim(),
            ));
        }
        files.extend(
            String::from_utf8_lossy(&output.stdout)
                .split_terminator('\0')
                .map(str::to_owned),
        );
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn pull_request(workflow: &Value) -> Option<&Value> {
    let trigger = workflow
        .get("on")
        .or_else(|| workflow.get(Value::Bool(true)))?;
    match trigger {
        Value::Mapping(map) => map.get("pull_request"),
        Value::Sequence(events) => events
            .iter()
            .find(|event| event.as_str() == Some("pull_request")),
        _ => (trigger.as_str() == Some("pull_request")).then_some(trigger),
    }
}

fn contains_homeboy_action(workflow: &Value) -> bool {
    workflow["jobs"].as_mapping().is_some_and(|jobs| {
        jobs.values().any(|job| {
            reusable_homeboy(&job["uses"])
                || job["steps"]
                    .as_sequence()
                    .is_some_and(|steps| steps.iter().any(|step| composite_homeboy(&step["uses"])))
        })
    })
}

fn uses(value: &Value, name: &str) -> bool {
    value
        .as_str()
        .and_then(|s| s.split_once('@'))
        .is_some_and(|(action, _)| action.eq_ignore_ascii_case(name))
}

fn reusable_homeboy(value: &Value) -> bool {
    uses(value, "Extra-Chill/homeboy-action/.github/workflows/ci.yml")
}

fn composite_homeboy(value: &Value) -> bool {
    uses(value, "Extra-Chill/homeboy-action")
}

fn skip(skipped: &mut Vec<WorkflowSkip>, source: &WorkflowSource, reason: impl Into<String>) {
    skipped.push(WorkflowSkip {
        source: source.clone(),
        reason: reason.into(),
    });
}

fn selected(trigger: &Value, files: &[String]) -> std::result::Result<bool, &'static str> {
    let include = trigger.get("paths");
    let ignore = trigger.get("paths-ignore");
    let (value, exclude_only) = match (include, ignore) {
        (Some(_), Some(_)) => return Err("PR paths and paths-ignore cannot be combined"),
        (Some(value), None) => (value, false),
        (None, Some(value)) => (value, true),
        (None, None) => return Ok(true),
    };
    let patterns = value
        .as_sequence()
        .ok_or("expected a list of PR path patterns")?
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|p| !p.contains("${{"))
                .ok_or("unsupported PR path pattern")
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(files.iter().any(|file| {
        if exclude_only {
            !patterns.iter().any(|p| glob_match::glob_match(p, file))
        } else {
            patterns.iter().fold(false, |included, p| {
                let (pattern, positive) = p.strip_prefix('!').map_or((*p, true), |p| (p, false));
                if glob_match::glob_match(pattern, file) {
                    positive
                } else {
                    included
                }
            })
        }
    }))
}

fn add_workflow(
    plan: &mut WorkflowPlan,
    source: &WorkflowSource,
    workflow: &Value,
    target: (&Path, &str, Option<&str>),
    include_run_steps: bool,
) {
    let trigger = pull_request(workflow).expect("PR workflow selected before projection");
    match selected(trigger, &plan.changed_files) {
        Ok(true) => {}
        Ok(false) => {
            skip(
                &mut plan.skipped,
                source,
                "PR path filters did not match the changed files",
            );
            return;
        }
        Err(reason) => {
            skip(&mut plan.skipped, source, reason);
            return;
        }
    }
    if ["branches", "branches-ignore"]
        .iter()
        .any(|key| trigger.get(*key).is_some())
    {
        skip(
            &mut plan.skipped,
            source,
            "PR branch filters require GitHub event context",
        );
        return;
    }
    let Some(jobs) = workflow["jobs"].as_mapping() else {
        skip(&mut plan.skipped, source, "missing or invalid jobs mapping");
        return;
    };
    for (id, job) in jobs {
        let source = WorkflowSource {
            job: id.as_str().map(str::to_owned),
            ..source.clone()
        };
        add_job(plan, &source, workflow, job, target, include_run_steps);
    }
}

fn add_job(
    plan: &mut WorkflowPlan,
    source: &WorkflowSource,
    workflow: &Value,
    job: &Value,
    target: (&Path, &str, Option<&str>),
    include_run_steps: bool,
) {
    if !include_run_steps
        && !reusable_homeboy(&job["uses"])
        && !job["steps"]
            .as_sequence()
            .is_some_and(|steps| steps.iter().any(|step| composite_homeboy(&step["uses"])))
    {
        return;
    }
    for key in [
        "if",
        "strategy",
        "container",
        "services",
        "needs",
        "continue-on-error",
    ] {
        if job.get(key).is_some() {
            skip(&mut plan.skipped, source, format!("unsupported job {key}"));
            return;
        }
    }
    if reusable_homeboy(&job["uses"]) {
        add_action(plan, source, job, target, true, BTreeMap::new());
        return;
    }
    if let Some(action) = job["uses"].as_str() {
        skip(
            &mut plan.skipped,
            source,
            format!("unsupported reusable workflow: {action}"),
        );
        return;
    }
    let Some(steps) = job["steps"].as_sequence() else {
        skip(&mut plan.skipped, source, "missing or invalid job steps");
        return;
    };
    for (index, step) in steps.iter().enumerate() {
        let source = WorkflowSource {
            step: Some(index + 1),
            ..source.clone()
        };
        if step.get("run").is_some() && !include_run_steps {
            continue;
        }
        if step.get("if").is_some() || step.get("continue-on-error").is_some() {
            skip(
                &mut plan.skipped,
                &source,
                "unsupported step condition or failure policy",
            );
            continue;
        }
        if composite_homeboy(&step["uses"]) {
            match env([workflow, job, step]) {
                Ok(env) => add_action(plan, &source, step, target, false, env),
                Err(reason) => skip(&mut plan.skipped, &source, reason),
            }
        } else if uses(&step["uses"], "actions/checkout") && step["with"].is_null() {
            // The local checkout is already present.
        } else if let Some(action) = step["uses"].as_str() {
            skip(
                &mut plan.skipped,
                &source,
                format!("unsupported action: {action}"),
            );
        } else {
            match shell_command(&source, workflow, job, step) {
                Ok(command) => plan.commands.push(command),
                Err(reason) => skip(&mut plan.skipped, &source, reason),
            }
        }
    }
}

fn env(layers: [&Value; 3]) -> std::result::Result<BTreeMap<String, String>, &'static str> {
    let mut env = BTreeMap::new();
    for layer in layers {
        let Some(incoming) = layer.get("env") else {
            continue;
        };
        for (key, value) in incoming.as_mapping().ok_or("unsupported env mapping")? {
            let key = key.as_str().ok_or("invalid env name")?;
            let value = literal(value).ok_or("unsupported env value or expression")?;
            env.insert(key.to_owned(), value);
        }
    }
    Ok(env)
}

fn literal(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.contains("${{") => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn relative_directory(path: &str) -> std::result::Result<PathBuf, &'static str> {
    let path = Path::new(if path.is_empty() { "." } else { path });
    if path
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err("working directory is not repository-relative");
    }
    Ok(path.to_path_buf())
}

fn shell_command(
    source: &WorkflowSource,
    workflow: &Value,
    job: &Value,
    step: &Value,
) -> std::result::Result<WorkflowCommand, &'static str> {
    let setting = |key: &str| {
        step.get(key)
            .or_else(|| job["defaults"]["run"].get(key))
            .or_else(|| workflow["defaults"]["run"].get(key))
    };
    let directory = setting("working-directory")
        .map_or(Some("".to_owned()), literal)
        .ok_or("unsupported working-directory expression")?;
    let shell = setting("shell")
        .map_or(Some("default".to_owned()), literal)
        .ok_or("unsupported shell expression")?;
    if !matches!(shell.as_str(), "default" | "bash" | "sh") {
        return Err("unsupported shell (expected bash or sh)");
    }
    let run = literal(&step["run"]).ok_or("missing run script or unsupported GitHub expression")?;
    Ok(WorkflowCommand {
        source: source.clone(),
        working_directory: relative_directory(&directory)?,
        env: env([workflow, job, step])?,
        command: Command::Shell { run, shell },
    })
}

fn add_action(
    plan: &mut WorkflowPlan,
    source: &WorkflowSource,
    node: &Value,
    target: (&Path, &str, Option<&str>),
    reusable: bool,
    mut env: BTreeMap<String, String>,
) {
    match action_commands(node, target, reusable, &mut env) {
        Ok(commands) => {
            plan.commands.extend(
                commands
                    .into_iter()
                    .map(|(directory, argv)| WorkflowCommand {
                        source: source.clone(),
                        working_directory: directory,
                        env: env.clone(),
                        command: Command::Homeboy { argv },
                    }),
            )
        }
        Err(reason) => skip(&mut plan.skipped, source, reason),
    }
}

fn action_commands(
    node: &Value,
    (root, component, base): (&Path, &str, Option<&str>),
    reusable: bool,
    env: &mut BTreeMap<String, String>,
) -> std::result::Result<Vec<(PathBuf, Vec<String>)>, &'static str> {
    let input = |key: &str, default: &str| {
        node["with"]
            .get(key)
            .map_or_else(|| Some(default.to_owned()), literal)
            .ok_or("unsupported homeboy-action input expression")
    };
    if input("prepare-only", "false")? == "true" {
        return Ok(Vec::new());
    }
    if !input("components", "")?.is_empty() {
        return Err("unsupported homeboy-action components matrix");
    }
    let commands = input("commands", "review lint,review test")?;
    let commands = if commands.trim().is_empty() {
        "review lint,review test"
    } else {
        &commands
    };
    let args = shell_words(&input("args", "")?)?;
    let directory = relative_directory(&input("component", "")?)?;
    let directory = if root.join(&directory).join("homeboy.json").is_file() {
        directory
    } else {
        PathBuf::from(".")
    };
    let target = portable_id(&root.join(&directory))?.unwrap_or_else(|| component.to_owned());
    let timeout = input("test-timeout-seconds", "")?;
    if !timeout.is_empty() {
        env.insert("HOMEBOY_TEST_TIMEOUT_SECONDS".into(), timeout);
    }
    if reusable {
        let profile = input("nextest-profile", "default")?;
        env.insert("NEXTEST_PROFILE".into(), profile);
    } else if commands.split(',').any(|cmd| {
        shlex::split(cmd).is_some_and(|words| {
            matches!(words.as_slice(), [lint, ..] if lint == "lint")
                || matches!(words.as_slice(), [review, lint, ..] if review == "review" && lint == "lint")
        })
    }) {
        env.insert("HOMEBOY_SKIP_LINT".into(), "1".into());
    }
    let scope = input("scope", "auto")?;
    if !matches!(scope.as_str(), "full" | "changed" | "auto" | "") {
        return Err("unsupported homeboy-action scope");
    }
    let mut tests = Vec::new();
    for command in commands.split(',') {
        let words = shell_words(command)?;
        let options = match words.as_slice() {
            [test, options @ ..] if test == "test" => options,
            [review, test, options @ ..] if review == "review" && test == "test" => options,
            _ => continue,
        };
        let mut argv = vec![
            "review".to_owned(),
            "test".to_owned(),
            target.to_owned(),
            "--path".to_owned(),
            ".".to_owned(),
        ];
        argv.extend(options.iter().cloned());
        if let Some(base) = base.filter(|_| scope != "full") {
            argv.extend(["--changed-since".to_owned(), base.to_owned()]);
        }
        argv.extend(args.iter().cloned());
        tests.push((directory.clone(), argv));
    }
    Ok(tests)
}

fn portable_id(directory: &Path) -> std::result::Result<Option<String>, &'static str> {
    let path = directory.join("homeboy.json");
    if !path.is_file() {
        return Ok(None);
    }
    let raw =
        std::fs::read_to_string(path).map_err(|_| "cannot read homeboy-action component config")?;
    let config: serde_json::Value =
        serde_json::from_str(&raw).map_err(|_| "invalid homeboy-action component config")?;
    config["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .map(Some)
        .ok_or("homeboy-action component config has no id")
}

fn shell_words(raw: &str) -> std::result::Result<Vec<String>, &'static str> {
    // Forward literal argv only; do not interpret action argument strings as shell programs.
    if raw.contains(['$', '`', '\n', '\r']) {
        return Err("unsupported shell expansion in homeboy-action arguments");
    }
    shlex::split(raw).ok_or("invalid quoting in homeboy-action arguments")
}
