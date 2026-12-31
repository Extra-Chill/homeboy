//! Built-in delivery to the session that admitted the run. Sender configuration
//! belongs to the delivering host; the destination belongs to the run.

use std::io::Read;
use std::process::Command;
use std::time::{Duration, Instant};

use reqwest::{blocking::Client, Url};
use serde_json::{json, Value};

use crate::defaults::NotificationConfig;
use crate::notification_route::NotificationRoute;
use crate::notify::{
    NotifyDelivery, NotifyEvent, NotifyOutcome, NOTIFICATION_TRANSPORT_REJECTION_SCHEMA,
    NOTIFICATION_TRANSPORT_RESULT_SCHEMA,
};

pub(crate) const TRANSPORT: &str = "session";
const THREAD: &str = "HOMEBOY_SESSION_THREAD_ID";
const COMMAND: &str = "HOMEBOY_SESSION_SEND_COMMAND";
const URL: &str = "HOMEBOY_SESSION_SEND_URL";
const TOKEN: &str = "HOMEBOY_SESSION_SEND_TOKEN";
const TOKEN_FILE: &str = "HOMEBOY_SESSION_SEND_TOKEN_FILE";
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

pub(crate) fn route_from_env() -> crate::Result<Option<NotificationRoute>> {
    std::env::var_os(THREAD)
        .map(|thread| validate_thread(thread.to_str().unwrap_or_default()))
        .transpose()
}

pub(crate) fn ambient_route() -> crate::Result<Option<NotificationRoute>> {
    let Some(route) = route_from_env()? else {
        return Ok(None);
    };
    let config = crate::defaults::load_config().notifications;
    Ok((setting(&config, COMMAND).is_some() || setting(&config, URL).is_some()).then_some(route))
}

pub(crate) fn validate_thread(thread: &str) -> crate::Result<NotificationRoute> {
    if thread.trim().is_empty() || thread.contains(['\u{2028}', '\u{2029}']) {
        return Err(crate::Error::validation_invalid_argument(
            "notification_route",
            "session thread ID must be non-empty and single-line",
            None,
            None,
        ));
    }
    NotificationRoute::new(TRANSPORT, thread)
}

fn setting(config: &NotificationConfig, name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => config.transport_env.get(name).cloned(),
        Err(std::env::VarError::NotUnicode(_)) => None,
    }
    .map(|value| value.trim().to_owned())
    .filter(|value| !value.is_empty())
}

pub(crate) fn deliver(
    event: &NotifyEvent,
    config: &NotificationConfig,
    dry_run: bool,
    timeout: Duration,
) -> NotifyOutcome {
    let (result, error, exit_code) = match validate_thread(
        event.route.as_deref().unwrap_or_default(),
    ) {
        Err(error) => (
            json!({"status": "rejected", "attempts": 0, "terminal_rejection": {
                "schema": NOTIFICATION_TRANSPORT_REJECTION_SCHEMA,
                "reason_code": "invalid_route", "validation_field": "route"
            }}),
            Some(error.message),
            1,
        ),
        Ok(_) if dry_run => (json!({"status": "dry_run", "attempts": 0}), None, 0),
        Ok(_) if !event.kind.is_terminal() => (
            json!({"status": "skipped", "attempts": 0, "delivery": {"mode": "session", "reason": "outcomes_only"}}),
            None,
            0,
        ),
        Ok(route) => match send(config, &route.route, &prompt(event), timeout) {
            Ok(receipt) => (
                json!({"status": "delivered", "attempts": 1, "delivery": {"mode": "session"}, "receipt": receipt}),
                None,
                0,
            ),
            Err(failure) => (
                json!({"status": "failed", "delivery": {"mode": "session"}, "error": failure}),
                Some(failure.message),
                1,
            ),
        },
    };
    let mut result = result;
    result["schema"] = json!(NOTIFICATION_TRANSPORT_RESULT_SCHEMA);
    NotifyOutcome {
        delivered: result["status"] == if dry_run { "dry_run" } else { "delivered" },
        event_kind: event.kind,
        delivery: NotifyDelivery::Transport {
            extension_id: "homeboy".to_string(),
            transport_id: TRANSPORT.to_string(),
            command: Vec::new(),
            exit_code: Some(exit_code),
            payload_env: Vec::new(),
        },
        error,
        result: Some(result),
    }
}

fn prompt(event: &NotifyEvent) -> String {
    // with_payload already rendered the transport-neutral body and includes
    // the payload title when present. Do not repeat it in the prompt.
    if event
        .payload
        .as_ref()
        .is_some_and(|payload| payload.title.is_some())
    {
        return event.body.clone();
    }
    format!("{}\n\n{}", event.title, event.body)
}

#[derive(serde::Serialize)]
struct Failure {
    kind: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
}

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Self {
            kind: "delivery_error",
            message: message.into(),
            http_status: None,
        }
    }
}

fn send(
    config: &NotificationConfig,
    thread: &str,
    prompt: &str,
    timeout: Duration,
) -> Result<Value, Failure> {
    match (setting(config, COMMAND), setting(config, URL)) {
        (Some(command), None) => send_command(&command, thread, prompt, timeout),
        (None, Some(url)) => send_http(config, &url, thread, prompt, timeout),
        (Some(_), Some(_)) => Err(Failure::new("Configure only one session sender: HOMEBOY_SESSION_SEND_COMMAND or HOMEBOY_SESSION_SEND_URL.")),
        (None, None) => Err(Failure::new("No session sender is configured on the delivering host.")),
    }
}

fn send_command(
    command: &str,
    thread: &str,
    prompt: &str,
    timeout: Duration,
) -> Result<Value, Failure> {
    let mut argv = command.split_whitespace();
    let mut command = Command::new(argv.next().expect("non-empty command"));
    command
        .args(argv)
        .args(["--thread", thread, "--prompt", prompt]);
    command.current_dir(super::notify::transport_working_dir());
    let output = crate::extension::invoke::deadline_process::execute_deadline_process(
        command,
        &[],
        Instant::now() + timeout,
        Duration::from_secs(5),
        OUTPUT_LIMIT,
        "session sender",
    )
    .map_err(|_| Failure::new("Session delivery command could not be run to completion."))?;
    // The sender may print its endpoint or credentials: never forward its output.
    if !output.status.success() {
        return Err(Failure::new(format!(
            "Session delivery command failed: {}.",
            output.status
        )));
    }
    Ok(json!({"exit_code": 0}))
}

fn send_http(
    config: &NotificationConfig,
    endpoint: &str,
    thread: &str,
    prompt: &str,
    timeout: Duration,
) -> Result<Value, Failure> {
    let url = Url::parse(endpoint)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .ok_or_else(|| Failure::new("HOMEBOY_SESSION_SEND_URL must be a valid HTTP(S) URL."))?;
    let token = match (setting(config, TOKEN), setting(config, TOKEN_FILE)) {
        (Some(token), None) => token,
        (None, Some(file)) => std::fs::read_to_string(file)
            .map_err(|_| Failure::new("HOMEBOY_SESSION_SEND_TOKEN_FILE could not be read."))?
            .trim()
            .to_string(),
        _ => return Err(Failure::new("Configure exactly one of HOMEBOY_SESSION_SEND_TOKEN or HOMEBOY_SESSION_SEND_TOKEN_FILE.")),
    };
    if token.is_empty() {
        return Err(Failure::new("Session sender token is empty."));
    }
    let client = Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| Failure::new("Session delivery HTTP client could not be initialized."))?;
    let response = client
        .post(url)
        .bearer_auth(token)
        .json(&json!({"options": {"thread": thread, "prompt": prompt}}))
        .send()
        .map_err(|_| Failure::new("Session delivery endpoint could not be reached."))?;
    let status = response.status();
    if !status.is_success() {
        let mut failure = if matches!(status.as_u16(), 401 | 403) {
            Failure {
                kind: "auth_error",
                ..Failure::new("Session delivery endpoint rejected the configured token.")
            }
        } else {
            Failure::new(format!(
                "Session delivery endpoint returned status {}.",
                status.as_u16()
            ))
        };
        failure.http_status = Some(status.as_u16());
        return Err(failure);
    }
    let mut body = Vec::new();
    response
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| Failure::new("Session delivery response could not be read."))?;
    if body.len() > OUTPUT_LIMIT {
        return Err(Failure::new(
            "Session delivery response exceeded its size limit.",
        ));
    }
    let exit = body
        .rsplit(|&byte| byte == b'\n')
        .find_map(|line| serde_json::from_slice::<Value>(line).ok()?["exit"].as_i64());
    if let Some(exit) = exit.filter(|&exit| exit != 0) {
        return Err(Failure::new(format!(
            "Session delivery endpoint reported exit status {exit}."
        )));
    }
    let mut receipt = json!({"http_status": status.as_u16()});
    if let Some(exit) = exit {
        receipt["exit_code"] = json!(exit);
    }
    Ok(receipt)
}
