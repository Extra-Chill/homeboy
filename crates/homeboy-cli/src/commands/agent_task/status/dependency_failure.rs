//! Explain gate setup failures from the controller's retained diagnostic.
use homeboy::core::execution_contract::decode_uri_component_strict;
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
    let (run, id) = reference
        .strip_prefix("homeboy://run/")?
        .split_once("/artifact/")?;
    let run = decode_uri_component_strict(run)?;
    let id = decode_uri_component_strict(id)?;
    let store = ObservationStore::open_readonly().ok()?;
    let artifact = store.get_artifact(&id).ok()??;
    if artifact.run_id != run
        || artifact.artifact_type != "file"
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
    let package = lines()
        .find_map(|line| {
            // npm identifies the package by its failed lifecycle path.
            let path = npm_error_body(line)?.strip_prefix("path ")?;
            let package = path.rsplit_once("/node_modules/")?.1;
            (!package.is_empty()).then(|| bound(package))
        })
        .or_else(|| step["package"].as_str().map(bound));
    let error_line = lines().find_map(|line| {
        if let Some(body) = npm_error_body(line) {
            // Ignore npm's exit/path/command headers, not the actual error.
            return (!["code ", "path ", "command ", "A complete log"]
                .iter()
                .any(|prefix| body.starts_with(prefix)))
            .then(|| bound(line));
        }
        let lower = line.to_ascii_lowercase();
        (lower.starts_with("error")
            || lower.contains("err_pnpm_")
            || lower.contains("does not support"))
        .then(|| bound(line))
    });
    let stderr_tail = stderr
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(5)
        .map(bound)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let exit = exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default();
    let package_label = package
        .as_ref()
        .map(|name| format!(", package {name}"))
        .unwrap_or_default();
    let cause = error_line
        .as_ref()
        .map(|line| format!(": {line}"))
        .unwrap_or_default();
    Some(json!({
        "adapter": adapter, "command": command, "exit_code": exit_code, "package": package,
        "error_line": error_line, "stderr_tail": stderr_tail, "artifact": artifact,
        "message": format!("Dependency setup: {adapter} `{command}`{exit}{package_label}{cause}"),
    }))
}

fn npm_error_body(line: &str) -> Option<&str> {
    line.strip_prefix("npm error ")
        .or_else(|| line.strip_prefix("npm ERR! "))
}
