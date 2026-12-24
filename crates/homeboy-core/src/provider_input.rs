//! Private input mailbox shared by the controller and the provider owner.
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

pub const STEER_PATH: &str = "/runner/provider-input";
pub const MAILBOX_ENV: &str = "HOMEBOY_PROVIDER_INPUT_MAILBOX";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    Seed(Vec<Message>),
    Steer(Message),
}

#[derive(Serialize, Deserialize)]
pub struct Relay {
    pub mailbox: uuid::Uuid,
    pub input: Input,
}

pub(crate) fn receive(body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let relay: Relay = serde_json::from_value(body.unwrap_or_default())
        .map_err(|err| Error::validation_invalid_argument("body", err.to_string(), None, None))?;
    transaction(
        &crate::paths::homeboy_data()?,
        &relay.mailbox.to_string(),
        |mailbox| match relay.input {
            Input::Seed(messages) => {
                mailbox.seed(messages);
                Ok(serde_json::Value::Null)
            }
            Input::Steer(message) => Ok(serde_json::json!(mailbox.submit(message))),
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    AmendedPrompt,
    LiveSession,
    Continuation,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: uuid::Uuid,
    pub text: String,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Mailbox {
    // None means the provider has not taken its initial prompt yet.
    live: Option<bool>,
    pub remote: Option<(String, uuid::Uuid)>,
    pub amendments: Vec<Message>,
    pub pending: Vec<Message>,
}

impl Mailbox {
    pub fn seed(&mut self, amendments: Vec<Message>) {
        for message in amendments {
            if !self.amendments.iter().any(|old| old.id == message.id) {
                self.amendments.push(message);
            }
        }
    }

    pub fn submit(&mut self, message: Message) -> Delivery {
        match self.live {
            None => {
                self.amendments.push(message);
                Delivery::AmendedPrompt
            }
            Some(true) => {
                self.pending.push(message);
                Delivery::LiveSession
            }
            Some(false) => Delivery::Continuation,
        }
    }

    /// Take the initial prompt. Amendments go directly after the task, which is
    /// the first `task_len` bytes; Homeboy's own rules may follow it.
    pub fn start(&mut self, live: bool, prompt: &mut String, task_len: usize) {
        self.live = Some(live);
        let amendments: String = self
            .amendments
            .iter()
            .map(|message| format!("\n\nOperator amendment:\n{}", message.text))
            .collect();
        prompt.insert_str(task_len, &amendments);
    }

    pub fn close(&mut self) -> Vec<Message> {
        self.live = Some(false);
        std::mem::take(&mut self.pending)
    }
}

/// The same lock arbitrates submitting input and taking the initial prompt.
/// Only the provider supervisor reads the private text; public history uses hashes.
pub fn transaction<T>(
    root: &Path,
    run_id: &str,
    operation: impl FnOnce(&mut Mailbox) -> Result<T>,
) -> Result<T> {
    let run_id = homeboy_engine_primitives::content_hash::sha256_hex(run_id.as_bytes());
    let dir = root.join("provider-input");
    let io = |err: std::io::Error| Error::internal_io(err.to_string(), None);
    fs::create_dir_all(&dir).map_err(io)?;
    let lock_path = dir.join(format!("{run_id}.lock"));
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(io)?;
    crate::config::lock_exclusive_bounded(&lock, &lock_path, "provider input")?;
    let path = dir.join(format!("{run_id}.json"));
    let original = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(io(err)),
    };
    let mut mailbox: Mailbox = original
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|err| Error::internal_json(err.to_string(), None))?
        .unwrap_or_default();
    let before = mailbox.clone();
    let value = operation(&mut mailbox)?;
    if mailbox != before {
        homeboy_engine_primitives::local_files::write_json_file_owner_only(&path, &mailbox)?;
    }
    Ok(value)
}
