//! Rig-declared span classification metadata (`trace_span_metadata` in rig
//! specs).

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Default)]
pub struct TraceSpanMetadata {
    #[serde(default, skip_serializing_if = "is_default_bool")]
    pub critical: bool,
    #[serde(default, skip_serializing_if = "is_default_bool")]
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "is_default_bool")]
    pub cacheable: bool,
    #[serde(default, skip_serializing_if = "is_default_bool")]
    pub prewarmable: bool,
    #[serde(default, skip_serializing_if = "is_default_bool")]
    pub deferrable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

fn is_default_bool(value: &bool) -> bool {
    !*value
}
