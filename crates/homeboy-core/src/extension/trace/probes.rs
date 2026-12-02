//! Rig-declared trace probe configuration (`trace_probes` in rig specs).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TraceProbeConfig {
    #[serde(rename = "log.tail")]
    LogTail {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grep: Option<String>,
        #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
        match_pattern: Option<String>,
    },
    #[serde(rename = "process.snapshot")]
    ProcessSnapshot {
        pattern: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_ms: Option<u64>,
    },
    #[serde(rename = "file.watch")]
    FileWatch {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_ms: Option<u64>,
    },
    #[serde(rename = "port.snapshot")]
    PortSnapshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        #[serde(
            default,
            rename = "port-range",
            skip_serializing_if = "Option::is_none"
        )]
        port_range: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_ms: Option<u64>,
    },
    #[serde(rename = "http.poll")]
    HttpPoll {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_ms: Option<u64>,
        #[serde(
            default,
            rename = "assert-status",
            skip_serializing_if = "Option::is_none"
        )]
        assert_status: Option<u16>,
    },
    #[serde(rename = "http.egress")]
    HttpEgress {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default = "default_http_egress_capture")]
        capture: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_body_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redact_headers: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listen_port: Option<u16>,
    },
    #[serde(rename = "cmd.run")]
    CmdRun {
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
    },
}

fn default_http_egress_capture() -> String {
    "summary".to_string()
}
