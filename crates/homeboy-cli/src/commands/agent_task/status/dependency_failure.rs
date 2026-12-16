//! Explain gate setup failures from the controller's retained diagnostic.
use homeboy::core::observation::ObservationStore;
use serde_json::{json, Value};

pub(super) fn project(gate: &Value) -> Option<Value> {
    let receipt = &gate["lab_receipt"];
    if gate["visibility"] == "private" && gate["reveal_policy"] != "full_evidence" {
        return None;
    }
    let inline = &receipt["diagnostic"];
    if receipt["error_code"] != "dependency_step_failed"
        && inline["code"] != "dependency_step_failed"
    {
        return None;
    }
    let artifact_ref = receipt["artifact_ref"].as_str();
    let recorded = artifact_ref.and_then(read_diagnostic);
    let step = recorded
        .as_ref()
        .and_then(diagnostic_outcome)
        .or_else(|| {
            recorded
                .as_ref()?
                .get("setup")?
                .as_array()?
                .iter()
                .find(|step| step["status"] == "failed")
        })
        .or_else(|| diagnostic_outcome(inline))
        .or_else(|| {
            gate["setup"]
                .as_array()?
                .iter()
                .rev()
                .find(|step| step["status"] == "failed")
        })?;
    summarize(step, artifact_ref)
}

/// The dependency install that stopped a Cook before its agent ran
/// (`dependency_hydration_failed`), explained from the gate receipt its
/// failure references. That receipt keeps the install's full output, so this
/// names the failing package and its error rather than the install's closing
/// summary line.
pub(super) fn project_pre_execution(
    record: &homeboy::agents::agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<Value> {
    let failure = &record.metadata["pre_execution_failure"];
    if failure["error_code"] != homeboy::core::ErrorCode::DependencyHydrationFailed.as_str() {
        return None;
    }
    let artifact_ref = failure["details"]["artifact_ref"].as_str()?;
    project(&json!({
        "lab_receipt": {"error_code": "dependency_step_failed", "artifact_ref": artifact_ref}
    }))
}

fn diagnostic_outcome(diagnostic: &Value) -> Option<&Value> {
    [
        "/details/cause/outcome",
        "/details/cause",
        "/details/outcome",
        "/details",
        "/outcome",
        "/report/lab_receipt/diagnostic/outcome",
    ]
    .into_iter()
    .find_map(|path| {
        diagnostic
            .pointer(path)
            .filter(|step| step["provider_id"].is_string())
    })
    .or_else(|| {
        diagnostic
            .pointer("/details/diagnostic")
            .and_then(diagnostic_outcome)
    })
}

fn read_diagnostic(reference: &str) -> Option<Value> {
    let store = ObservationStore::open_readonly().ok()?;
    let artifact = store.get_artifact_for_handle(reference).ok()??;
    if artifact.artifact_type != "file"
        || !matches!(
            artifact.kind.as_str(),
            "lab-gate-diagnostic" | "admitted-lab-gate-receipt"
        )
        || artifact.metadata_json["visibility"] == "private"
    {
        return None;
    }
    let bytes = crate::commands::runs::artifact_show::read_artifact(&artifact, 1024 * 1024).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn summarize(step: &Value, artifact: Option<&str>) -> Option<Value> {
    let bound = |text: &str| {
        homeboy_engine_primitives::text::truncate_chars(
            &homeboy::core::redaction::redact_string(text),
            280,
            "…",
        )
    };
    let adapter = bound(step["provider_id"].as_str()?);
    let command = step["command"].as_str().map(str::to_owned).or_else(|| {
        Some(
            step["command"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        )
    })?;
    let command = bound(&command);
    let exit_code = step["exit_code"].as_i64();
    let stderr = step["stderr"].as_str().unwrap_or_default();
    let stdout = step["stdout"].as_str().unwrap_or_default();
    let lines = || stderr.lines().chain(stdout.lines()).map(str::trim);
    let mut failed_packages = Vec::new();
    for package in lines().filter_map(yarn_failed_package) {
        if !failed_packages.contains(&package) {
            failed_packages.push(package);
        }
    }
    let yarn_errors = || {
        lines()
            .filter_map(yarn_build_stderr)
            .filter(|(package, _)| failed_packages.is_empty() || failed_packages.contains(package))
            .filter(|(_, body)| {
                !body.contains("throw new Error(")
                    && !body.contains("${")
                    && dependency_error(body).is_some()
            })
    };
    let yarn_error = yarn_errors()
        .find(|(_, body)| body.starts_with("Error:") || body.starts_with("ERROR:"))
        .or_else(|| yarn_errors().next());
    if let Some((package, _)) = yarn_error {
        if failed_packages.is_empty() {
            failed_packages.push(package);
        }
    }
    let primary_yarn_package = yarn_error
        .map(|(package, _)| package)
        .or_else(|| failed_packages.first().copied());
    let package = primary_yarn_package
        .map(bound)
        .or_else(|| {
            lines().find_map(|line| {
                // npm identifies the package by its failed lifecycle path.
                let path = npm_error_body(line)?.strip_prefix("path ")?;
                let package = path.rsplit_once("/node_modules/")?.1;
                (!package.is_empty()).then(|| bound(package))
            })
        })
        .or_else(|| step["package"].as_str().map(bound));
    let packages = if failed_packages.is_empty() {
        package.iter().cloned().collect::<Vec<_>>()
    } else {
        failed_packages.into_iter().map(bound).collect()
    };
    let stderr_error = stderr.lines().find_map(dependency_error);
    let all_lines = lines().collect::<Vec<_>>();
    let error_line = stderr_error
        .map(str::to_owned)
        .or_else(|| yarn_error.map(|(package, body)| yarn_error_message(&all_lines, package, body)))
        .or_else(|| stdout.lines().find_map(dependency_error).map(str::to_owned))
        .map(|line| bound(&line));
    // Yarn can print lifecycle stderr on stdout while stderr itself only has a Corepack notice.
    let yarn_tail = primary_yarn_package
        .filter(|_| stderr_error.is_none())
        .map(|package| {
            output_tail(
                stdout.lines().rev().map(str::trim).filter_map(|line| {
                    if let Some((owner, body)) = yarn_build_stderr(line) {
                        (owner == package).then_some(body)
                    } else {
                        (yarn_failed_package(line) == Some(package)).then_some(line)
                    }
                }),
                bound,
            )
        });
    let stderr_tail = yarn_tail
        .filter(|tail| !tail.is_empty())
        .unwrap_or_else(|| output_tail(stderr.lines().rev(), bound));
    let exit = exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default();
    let package_label = match packages.as_slice() {
        [] => String::new(),
        [name] => format!(", package {name}"),
        _ => format!(", packages {}", packages.join(", ")),
    };
    let cause = error_line
        .as_ref()
        .map(|line| format!(": {line}"))
        .unwrap_or_default();
    Some(json!({
        "adapter": adapter, "command": command, "exit_code": exit_code,
        "package": package, "packages": packages,
        "error_line": error_line, "stderr_tail": stderr_tail, "artifact": artifact,
        "message": format!("Dependency setup: {adapter} `{command}`{exit}{package_label}{cause}"),
    }))
}

fn dependency_error(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.starts_with("➤ YN") {
        return None;
    }
    if let Some(body) = npm_error_body(line) {
        // Ignore npm's exit/path/command headers, not the actual error.
        return (!["code ", "path ", "command ", "A complete log"]
            .iter()
            .any(|prefix| body.starts_with(prefix)))
        .then_some(line);
    }
    let lower = line.to_ascii_lowercase();
    (lower.starts_with("error")
        || lower.contains("err_pnpm_")
        || lower.contains("does not support"))
    .then_some(line)
}

fn output_tail<'a>(
    latest_first: impl Iterator<Item = &'a str>,
    bound: impl Fn(&str) -> String,
) -> String {
    let mut lines: Vec<_> = latest_first
        .filter(|line| !line.trim().is_empty())
        .take(5)
        .map(bound)
        .collect();
    lines.reverse();
    lines.join("\n")
}

fn yarn_build_stderr(line: &str) -> Option<(&str, &str)> {
    let (locator, body) = line.strip_prefix("➤ YN0000: │ ")?.split_once(" STDERR")?;
    // Yarn omits the separator after STDERR on blank lines.
    (body.is_empty() || body.starts_with(' '))
        .then(|| (yarn_package_name(locator), body.trim_start()))
}

/// A lifecycle error whose header carries no message (`Error:`) prints it on
/// the following lines, often inside a box. Join the header with those lines,
/// up to the first one that completes the sentence.
fn yarn_error_message(lines: &[&str], package: &str, body: &str) -> String {
    if !body.trim_end().ends_with(':') {
        return body.to_string();
    }
    let mut message = vec![body.trim_end().to_string()];
    let following = lines
        .iter()
        .skip_while(|line| yarn_build_stderr(line) != Some((package, body)))
        .skip(1)
        .filter_map(|line| yarn_build_stderr(line))
        .filter(|(owner, _)| *owner == package)
        .map(|(_, text)| text.trim_matches(|c: char| c.is_whitespace() || "║╔╗╚╝═│".contains(c)))
        .filter(|text| !text.is_empty());
    for text in following {
        if text.starts_with("at ") || message.len() > 3 {
            break;
        }
        message.push(text.to_string());
        if !text.ends_with(':') {
            break;
        }
    }
    message.join(" ")
}

fn yarn_failed_package(line: &str) -> Option<&str> {
    let (locator, _) = line
        .strip_prefix("➤ YN0009: │ ")?
        .split_once(" couldn't be built successfully")?;
    Some(yarn_package_name(locator))
}

fn yarn_package_name(locator: &str) -> &str {
    locator
        .split_once("@npm:")
        .map_or(locator, |(name, _)| name)
}

fn npm_error_body(line: &str) -> Option<&str> {
    line.strip_prefix("npm error ")
        .or_else(|| line.strip_prefix("npm ERR! "))
}
