use std::collections::HashMap;

use crate::engine::resource::ExtensionChildResourceSummary;

use super::ManagedSshSession;

pub mod delegated;
mod host;
mod local_exec;
mod resource_monitor;
mod runner_session;
mod ssh_client;
#[cfg(test)]
mod tests;

pub use delegated::DELEGATED_RUN_STATUS_FILE_ENV;
pub use host::{
    is_transient_ssh_error, server_host_resolves_only_to_loopback, server_uses_loopback_transport,
    ssh_auth_failure, ssh_host_key_rejected, ssh_transport_unreachable, SshAuthFailure,
    TRANSIENT_SSH_STDERR_PATTERNS,
};
pub use local_exec::{
    execute_local_command, execute_local_command_in_dir, execute_local_command_in_dir_with_timeout,
    execute_local_command_interactive, execute_local_command_passthrough, CHILD_PROGRESS_LABEL_ENV,
    CHILD_SECRET_ENV_NAMES_ENV,
};
pub use local_exec::{
    execute_local_command_passthrough_with_timeout, execute_local_command_stderr_passthrough,
    execute_local_command_stderr_passthrough_with_timeout,
};
pub use ssh_client::used_clean_ssh_session;

pub struct SshClient {
    pub host: String,
    pub user: String,
    pub port: u16,
    pub identity_file: Option<String>,
    pub auth: Option<ManagedSshSession>,
    /// When true, all commands run locally instead of over SSH.
    /// Set automatically when the server host is localhost/127.0.0.1/::1.
    pub is_local: bool,
    /// Environment variables to inject before remote commands.
    /// Values are passed through the shell, so `$PATH`-style expansion works.
    pub env: HashMap<String, String>,
}

pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    /// Whether Homeboy observed a complete, attributable terminal result from
    /// the child transport. This is transport state, not parsed presentation.
    pub observation: CommandObservation,
    pub child_resource: Option<ExtensionChildResourceSummary>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CommandObservation {
    #[default]
    Complete,
    StdinDeliveryFailed,
    Cancelled,
    StreamDrainTimedOut,
    TransportObservationFailed,
    SpawnFailed,
}

impl CommandObservation {
    pub fn code(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::StdinDeliveryFailed => "stdin_delivery_failed",
            Self::Cancelled => "cancelled",
            Self::StreamDrainTimedOut => "stream_drain_timed_out",
            Self::TransportObservationFailed => "transport_observation_failed",
            Self::SpawnFailed => "spawn_failed",
        }
    }
}
