//! Browser-evidence adapter declarations (`workloads.<kind>.browser_evidence`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceBrowserEvidenceAdapterConfig {
    pub id: String,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary_aliases: Vec<TraceBrowserSummaryAliasConfig>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_maps: Vec<TraceBrowserArtifactMapConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceBrowserSummaryAliasConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_total_keys: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub page_error_keys: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<TraceBrowserMetricAliasConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceBrowserMetricAliasConfig {
    pub metric: String,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceBrowserArtifactMapConfig {
    pub field: String,
}
