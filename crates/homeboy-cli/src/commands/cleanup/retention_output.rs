//! File-backed evidence and the workflow-facing view of an unattended pass.

use homeboy::core::daemon::workflow_job::{self, MAX_OUTPUT_BYTES};
use homeboy::core::error::posix_quote_arg;
use homeboy::core::io::{write_output_file_atomically, OutputWriteOptions};
use homeboy::core::output::OutputBudget;
use homeboy::core::{Error, Result};
use serde_json::Value;

use super::{bound_category_evidence, cleanup_detail_budget};
use crate::commands::utils::response::{
    cli_response_for_json_result_for_identity, CommandIdentity,
};

pub(super) fn present(full: Value, exit_code: i32) -> Result<Value> {
    let id = uuid::Uuid::new_v4();
    let path = match std::env::var(workflow_job::WORKFLOW_INSTANCE_ENV) {
        Ok(instance) => workflow_job::output_path(&instance, "retention")?
            .with_file_name(format!("details-{id}.json")),
        Err(_) => homeboy::core::paths::artifact_root()?
            .join("automatic-retention")
            .join(format!("{id}.json")),
    };
    let file = path.to_string_lossy();
    write_output_file_atomically(
        &path,
        serde_json::to_vec(&full).map_err(json_error)?,
        OutputWriteOptions::artifact(),
    )
    .map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("write retention evidence {file}")),
        )
    })?;
    let export = format!("cat -- {}", posix_quote_arg(&file));
    let resume = full["resume_command"].as_str().expect("retention command");
    let mut budget = cleanup_detail_budget(None);
    loop {
        let mut summary = summarize(full.clone(), budget, resume, &export);
        summary["detail_file"] = Value::from(file.as_ref());
        if fits_step(&summary, exit_code)? {
            return Ok(summary);
        }
        if budget.max_items == 0 {
            // An unusually large cursor (for example from an external
            // provider) must not crowd out the pass. The full value remains
            // in the detail file and the saved coordination state is unchanged.
            omit_large_cursors(&mut summary)?;
            if fits_step(&summary, exit_code)? {
                return Ok(summary);
            }
            return Err(Error::internal_unexpected(format!(
                "automatic retention progress exceeds the workflow output limit; see {file}"
            )));
        }
        budget.max_items /= 2;
        budget.max_bytes /= 2;
    }
}

fn fits_step(summary: &Value, exit_code: i32) -> Result<bool> {
    let envelope = cli_response_for_json_result_for_identity(
        &Ok(summary.clone()),
        exit_code,
        &CommandIdentity {
            command: "cleanup".into(),
            operation: Some("automatic-retention".into()),
        },
        None,
    );
    // The workflow checks the pretty-printed envelope, including its final
    // newline, before extracting data.
    Ok(serde_json::to_vec_pretty(&envelope)
        .map_err(json_error)?
        .len() as u64
        + 1
        < MAX_OUTPUT_BYTES)
}

fn summarize(mut value: Value, budget: OutputBudget, resume: &str, export: &str) -> Value {
    // Rotation and category rows carry progress, not just examples. Budget
    // the evidence inside each category without consuming its phase row.
    let rotation = value
        .as_object_mut()
        .expect("retention output")
        .remove("rotation")
        .expect("rotation");
    let mut categories = value["cleanup"]["categories"]
        .as_object_mut()
        .expect("inventory")
        .remove("categories")
        .expect("category rows");
    let rows = categories.as_array_mut().expect("category array");
    if budget.max_items == 0 {
        // Runner/provider fan-out can repeat a phase arbitrarily often.
        // Keep one representative row per phase; all rows and exact totals
        // are in the file and inventory-level totals below are untouched.
        let mut seen = std::collections::HashSet::new();
        let total = rows.len();
        rows.retain(|row| seen.insert(row["category"].to_string()));
        value["cleanup"]["categories"]["omitted_category_rows"] = Value::from(total - rows.len());
    }
    bound_category_evidence(&mut value, budget, resume, export);
    for row in rows {
        bound_category_evidence(row, budget, resume, export);
        if budget.max_items == 0 {
            retain_progress(row);
        }
    }
    if budget.max_items == 0 {
        // Keep the controller's cause even when category diagnostics move to disk.
        let mut failure = value["failure"].clone();
        if let Some(message) = failure["message"].as_str() {
            failure["message"] = Value::String(message.chars().take(4000).collect());
        }
        retain_progress(&mut value);
        if failure.is_object() {
            value["failure"] = failure;
        }
    }
    value["cleanup"]["categories"]["categories"] = categories;
    value["rotation"] = rotation;
    value
}

// Only used when the combined previews do not fit. Leave variable diagnostics
// and maps in the detail file, while keeping the fixed metrics and progress.
fn retain_progress(value: &mut Value) {
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    fields.retain(|key, child| {
        if key.ends_with("_truncation") {
            *child = serde_json::json!({ "omitted_items": child["omitted_items"] });
            return true;
        }
        if matches!(
            key.as_str(),
            "cleanup"
                | "output"
                | "categories"
                | "cargo_targets"
                | "runtime_tmp"
                | "repo_artifacts"
                | "reconciliation"
                | "storage"
                | "summary"
                | "metadata_payloads"
                | "resource_lifecycle"
                | "failure"
        ) && child.is_object()
        {
            retain_progress(child);
            return true;
        }
        matches!(
            key.as_str(),
            "command"
                | "resume_command"
                | "state_key"
                | "category"
                | "status"
                | "outcome"
                | "inventory_completeness"
                | "scan_complete"
                | "has_more"
                | "continuation_required"
                | "considered"
                | "reconciled"
                | "failed"
                | "omitted_category_rows"
                | "code"
        ) || key.contains("cursor")
            || (child.is_number() && (key.ends_with("_count") || key.ends_with("_bytes")))
            || child.as_array().is_some_and(Vec::is_empty)
    });
}

fn omit_large_cursors(value: &mut Value) -> Result<()> {
    match value {
        Value::Object(fields) => {
            let mut omitted = false;
            for (key, child) in fields.iter_mut() {
                if key.contains("cursor") {
                    // This is an opaque token, not text we can shorten.
                    if serde_json::to_vec_pretty(child).map_err(json_error)?.len() > 4096 {
                        *child = Value::Null;
                        omitted = true;
                    }
                } else {
                    omit_large_cursors(child)?;
                }
            }
            if omitted {
                fields.insert("cursor_in_detail_file".into(), Value::Bool(true));
            }
        }
        Value::Array(rows) => {
            for row in rows {
                omit_large_cursors(row)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn json_error(error: serde_json::Error) -> Error {
    Error::internal_json(
        error.to_string(),
        Some("serialize retention evidence".into()),
    )
}
