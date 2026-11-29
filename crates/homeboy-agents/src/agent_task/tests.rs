#![cfg(test)]

use super::*;
use serde_json::json;

#[test]
fn request_canonicalizes_artifact_declarations_from_expected_artifacts() {
    let mut request: AgentTaskRequest = serde_json::from_value(json!({
        "schema": AGENT_TASK_REQUEST_SCHEMA,
        "task_id": "task-artifact-normalization",
        "executor": { "backend": "sample-runtime" },
        "instructions": "Return artifacts.",
        "expected_artifacts": [" patch ", "analysis_report", ""],
        "artifact_declarations": [{
            "name": " analysis_report ",
            "type": "AnalysisReport",
            "artifact_schema": "example/analysis-report/v1",
            "required": false
        }]
    }))
    .expect("decode request with artifact declarations");

    request.normalize_artifact_declarations();

    assert_eq!(request.artifact_declarations.len(), 2);
    assert_eq!(request.artifact_declarations[0].name, "analysis_report");
    assert_eq!(
        request.artifact_declarations[0].artifact_type.as_deref(),
        Some("AnalysisReport")
    );
    assert_eq!(
        request.artifact_declarations[0].artifact_schema.as_deref(),
        Some("example/analysis-report/v1")
    );
    assert!(!request.artifact_declarations[0].required);
    assert_eq!(request.artifact_declarations[1].name, "patch");
    assert!(request.artifact_declarations[1].required);
}

#[test]
fn artifact_role_helpers_fall_back_to_metadata() {
    let artifact = AgentTaskArtifact {
        schema: AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
        id: "artifact-1".to_string(),
        kind: "json".to_string(),
        name: Some("result.json".to_string()),
        label: None,
        role: None,
        semantic_key: None,
        path: Some("artifacts/result.json".to_string()),
        url: None,
        mime: Some("application/json".to_string()),
        size_bytes: None,
        sha256: None,
        metadata: json!({
            "role": "summary",
            "semantic_key": "task.summary"
        }),
    };

    assert_eq!(artifact.display_label(), Some("result.json"));
    assert_eq!(artifact.declared_role(), Some("summary"));
    assert_eq!(artifact.declared_semantic_key(), Some("task.summary"));
}
