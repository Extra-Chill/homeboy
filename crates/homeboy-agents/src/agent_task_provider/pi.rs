//! Pi's native CLI contract. Process supervision remains in command_runner.
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use homeboy_engine_primitives::text::truncate_chars;
use serde_json::{json, Value};

use super::command_runner::ProviderReadinessInvocationResult;
use crate::agent_task::{
    AgentTaskDiagnostic, AgentTaskFailureClassification, AgentTaskOutcome, AgentTaskOutcomeStatus,
};
use crate::agent_task_process_containment::AgentTaskProcessContainment;

const OUTPUT_INSTRUCTIONS: &str = include_str!("pi-outputs.prompt.md");
const TIMEOUT_CONFIRMATION: &str = include_str!("pi-timeout-confirmation.prompt.md");
const RESUME_TIMEOUT: Duration =
    Duration::from_millis(crate::agent_task_timeout::PROVIDER_RESUME_TURN_MS);

/// What a resumed session may do in its one turn.
#[derive(Clone, Copy, PartialEq)]
enum ResumeTurn {
    /// Restate or correct outputs of finished work, with tools off.
    Restate(usize),
    /// Settle the worktree of a session stopped at its deadline, with tools.
    ConfirmCandidate,
}

pub(super) fn command(config: &Value) -> Result<(String, Vec<String>), String> {
    let program = config
        .get("command")
        .cloned()
        .or_else(|| std::env::var("HOMEBOY_PI_COMMAND").ok().map(Value::String))
        .unwrap_or(json!("pi"));
    let program = program
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("executor.config.command must be a non-empty string when provided.")?
        .trim()
        .to_string();
    let args = config
        .get("command_args")
        .cloned()
        .or_else(|| {
            std::env::var("HOMEBOY_PI_COMMAND_ARGS")
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .filter(Value::is_array)
        })
        .unwrap_or(json!([]));
    let args = args
        .as_array()
        .ok_or("executor.config.command_args must be an array of strings when provided.")?;
    let mut normalized = vec!["--mode".into(), "rpc".into()];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = arg
            .as_str()
            .ok_or("executor.config.command_args must contain strings")?;
        if arg == "--mode" {
            args.next();
        } else if !arg.starts_with("--mode=") {
            normalized.push(arg.to_owned());
        }
    }
    Ok((program, normalized))
}

pub(super) fn agent_dir(config: &Value, env: &[(String, String)]) -> String {
    let lookup = |name: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
    };
    let home = lookup("HOME").unwrap_or_default();
    if let Some(dir) = config["pi_agent_dir"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if dir == "~" {
            return home;
        }
        if let Some(suffix) = dir.strip_prefix("~/") {
            return Path::new(&home).join(suffix).display().to_string();
        }
        return dir.to_string();
    }
    lookup("PI_CODING_AGENT_DIR")
        .unwrap_or_else(|| Path::new(&home).join(".pi/agent").display().to_string())
}

fn safe_segment(text: &str) -> String {
    let mut result = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
            result.push(ch);
        } else if !result.ends_with('-') {
            result.push('-');
        }
    }
    let result = result.trim_matches('-');
    if result.is_empty() {
        "agent-task".into()
    } else {
        result.into()
    }
}

pub(super) fn session_path(artifacts: &Path, task_id: &str) -> std::path::PathBuf {
    artifacts.join(format!("{}-pi-session.jsonl", safe_segment(task_id)))
}

fn declarations(request: &Value) -> Vec<Value> {
    let direct = request["output_declarations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut declarations = request["inputs"]["required_outputs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    declarations.retain(|d| !direct.iter().any(|other| other["name"] == d["name"]));
    declarations.extend(direct);
    declarations.retain(|d| d["name"].as_str().is_some_and(|s| !s.trim().is_empty()));
    for declaration in &mut declarations {
        declaration["name"] = json!(declaration["name"].as_str().unwrap().trim());
        declaration["required"] = json!(declaration["required"] == true);
        if declaration.get("json_schema").is_none() {
            if let Some(schema) = declaration.get("structural_schema").cloned() {
                declaration["json_schema"] = schema;
            }
        }
        declaration
            .as_object_mut()
            .unwrap()
            .remove("structural_schema");
    }
    declarations
}

pub(super) fn args(
    request: &Value,
    artifacts: &Path,
    mut args: Vec<String>,
) -> Result<(Vec<String>, String), String> {
    let config = &request["executor"]["config"];
    let task_id = request["task_id"].as_str().unwrap_or_default();
    if artifacts.as_os_str().is_empty() {
        args.push("--no-session".into());
    } else {
        std::fs::create_dir_all(artifacts).map_err(|e| e.to_string())?;
        args.extend([
            "--session".into(),
            session_path(artifacts, task_id).display().to_string(),
        ]);
    }
    if let Some(model) = config["model"]
        .as_str()
        .or(request["executor"]["model"].as_str())
        .or(request["model"].as_str())
        .filter(|s| !s.is_empty())
    {
        args.extend(["--model".into(), model.into()]);
    }
    let mut prompt = request["instructions"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let suffix = output_instructions(request);
    if !suffix.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&suffix);
    }
    Ok((args, prompt))
}

/// The prompt suffix asking for the request's declared outputs, if any.
fn output_instructions(request: &Value) -> String {
    let declared = declarations(request);
    if declared.is_empty() {
        return String::new();
    }
    request["executor"]["config"]["output_instructions_template"]
        .as_str()
        .unwrap_or(OUTPUT_INSTRUCTIONS)
        .replace(
            "{{declarations}}",
            &serde_json::to_string(&declared).unwrap(),
        )
        .trim()
        .to_string()
}

/// Resume a finished session once, with tools off, when its final answer
/// omitted required declared outputs or emitted one that fails its contract.
/// The session that did the work can restate or correct it in one turn; a
/// fresh attempt has to re-read the repository and often fails (#16821).
/// `invalid` lists `(output, error)` pairs for present-but-invalid outputs and
/// re-checks the resumed reply. `args` are the first run's arguments;
/// `command` builds each resume process. Any failure leaves
/// `result` unchanged.
///
/// An output restated for an omission faces the same contract as a first
/// answer: when it fails, the session gets the same correction turn.
pub(super) fn resume_for_unusable_outputs(
    result: &mut AgentTaskOutcome,
    request: &Value,
    args: &[String],
    artifacts: &Path,
    command: &dyn Fn() -> Option<Command>,
    stopped: &dyn Fn() -> bool,
    invalid: &dyn Fn(&Value) -> Vec<(String, String)>,
) {
    for turn in 1..=2 {
        let turn = ResumeTurn::Restate(turn);
        if !resume_turn(
            result,
            request,
            args,
            artifacts,
            turn,
            command(),
            stopped,
            invalid,
        ) {
            return;
        }
    }
}

/// Give a session killed at its deadline one short turn, after the process and
/// its tool call have settled, to check its diff, restore anything it broke on
/// purpose, and supply its required declared outputs (#20438, #21118). The
/// timeout stays the run's verdict. The outputs are the confirmation: without
/// them the harvested candidate is not published.
pub(super) fn confirm_candidate_after_timeout(
    result: &mut AgentTaskOutcome,
    request: &Value,
    args: &[String],
    artifacts: &Path,
    command: Option<Command>,
    stopped: &dyn Fn() -> bool,
) {
    let missing: Vec<String> = declarations(request)
        .iter()
        .filter(|d| d["required"] == true)
        .filter_map(|d| d["name"].as_str())
        .filter(|name| result.outputs.get(name).is_none())
        .map(str::to_string)
        .collect();
    if missing.is_empty() {
        return;
    }
    let mut probe = AgentTaskOutcome {
        task_id: result.task_id.clone(),
        status: AgentTaskOutcomeStatus::Failed,
        diagnostics: vec![AgentTaskDiagnostic {
            class: "pi.required_outputs_missing".into(),
            message: String::new(),
            data: json!({ "missing_outputs": missing }),
        }],
        ..Default::default()
    };
    let turn = ResumeTurn::ConfirmCandidate;
    if !resume_turn(
        &mut probe,
        request,
        args,
        artifacts,
        turn,
        command,
        stopped,
        &|_| Vec::new(),
    ) {
        return;
    }
    if !result.outputs.is_object() {
        result.outputs = json!({});
    }
    if let Value::Object(supplied) = probe.outputs {
        for (name, value) in supplied {
            result.outputs[name.as_str()] = value;
        }
    }
    result.diagnostics.extend(probe.diagnostics);
}

/// One resume turn. Returns whether it changed `result`.
#[allow(clippy::too_many_arguments)]
fn resume_turn(
    result: &mut AgentTaskOutcome,
    request: &Value,
    args: &[String],
    artifacts: &Path,
    turn: ResumeTurn,
    command: Option<Command>,
    stopped: &dyn Fn() -> bool,
    invalid: &dyn Fn(&Value) -> Vec<(String, String)>,
) -> bool {
    let missing_index = result
        .diagnostics
        .iter()
        .position(|d| d.class == "pi.required_outputs_missing");
    let missing: Vec<String> = missing_index
        .map(|index| {
            result.diagnostics[index].data["missing_outputs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let rejected = if result.status == AgentTaskOutcomeStatus::Succeeded {
        invalid(&result.outputs)
    } else {
        Vec::new()
    };
    if missing.is_empty() && rejected.is_empty() {
        return false;
    }
    let (Some(mut command), true) = (command, args.iter().any(|a| a == "--session")) else {
        return false;
    };
    let mut feedback = Vec::new();
    if turn == ResumeTurn::ConfirmCandidate {
        feedback.push(TIMEOUT_CONFIRMATION.trim().to_string());
    } else if !missing.is_empty() {
        feedback.push(format!(
            "Your final answer did not include the required output(s): {}. Describe the work you just finished.",
            missing.join(", ")
        ));
    }
    for (name, error) in &rejected {
        feedback.push(format!(
            "Your output `{name}` was rejected: {error} Re-emit it corrected; keep everything else."
        ));
    }
    let prompt = format!(
        "{}\n\n{}",
        feedback.join("\n"),
        output_instructions(request)
    );
    let task = safe_segment(request["task_id"].as_str().unwrap_or_default());
    let suffix = match turn {
        ResumeTurn::Restate(1) => String::new(),
        ResumeTurn::Restate(turn) => format!("-{turn}"),
        ResumeTurn::ConfirmCandidate => "-confirm".to_string(),
    };
    let stdout_path = artifacts.join(format!("{task}-pi-resume{suffix}.jsonl"));
    command.args(args);
    if turn != ResumeTurn::ConfirmCandidate {
        command.arg("--no-tools");
    }
    // The confirming turn runs tools, so the turn owns its whole process tree.
    let Ok(containment) = AgentTaskProcessContainment::prepare_agent(&mut command) else {
        return false;
    };
    let Ok(child) = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let Ok(mut child) = containment.supervise(child) else {
        return false;
    };
    let (Some(stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
        return false;
    };
    let reader = std::thread::spawn(move || {
        let mut retained = std::fs::File::create(stdout_path).ok();
        let mut stream = String::new();
        let mut input = Some(stdin);
        if let Some(stdin) = input.as_mut() {
            let _ = write_rpc(stdin, "prompt", "initial", &prompt);
        }
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(file) = &mut retained {
                let _ = writeln!(file, "{line}");
            }
            if rpc_settled(&line) {
                input.take();
            }
            stream.push_str(&line);
            stream.push('\n');
        }
        stream
    });
    let deadline = Instant::now() + RESUME_TIMEOUT;
    let mut poll_interval = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline && !stopped() => {
                std::thread::sleep(poll_interval);
                poll_interval = (poll_interval * 2).min(Duration::from_millis(200));
            }
            _ => {
                let _ = child.terminate_live();
                return false;
            }
        }
    };
    // Reap before joining the reader: a descendant may still hold the pipe.
    let _ = child.reap_after_exit();
    let stream = reader.join().unwrap_or_default();
    let resumed = outcome(request, &stream, "", status.code(), "", None);
    let Value::Object(supplied) = resumed.outputs.clone() else {
        return false;
    };
    let mut merged = result.outputs.clone();
    if !merged.is_object() {
        merged = json!({});
    }
    let mut corrected = Vec::new();
    for (name, _) in &rejected {
        if let Some(value) = supplied.get(name) {
            let candidate = json!({ (name.as_str()): value });
            if invalid(&candidate).is_empty() {
                merged[name.as_str()] = value.clone();
                corrected.push(name.clone());
            }
        }
    }
    let restated: Vec<String> = missing
        .iter()
        .filter(|name| supplied.contains_key(name.as_str()))
        .cloned()
        .collect();
    let all_missing_restated = !missing.is_empty() && restated.len() == missing.len();
    if all_missing_restated {
        for name in &missing {
            merged[name.as_str()] = supplied[name.as_str()].clone();
        }
    }
    if corrected.is_empty() && !all_missing_restated {
        return false;
    }
    result.outputs = merged;
    if all_missing_restated {
        let names = missing.join(", ");
        result.status = AgentTaskOutcomeStatus::Succeeded;
        result.failure_classification = None;
        result.summary = Some(format!(
            "Pi completed the task; resuming its session supplied the omitted output(s): {names}."
        ));
        result.diagnostics[missing_index.expect("missing outputs have a diagnostic")] =
            AgentTaskDiagnostic {
                class: "pi.required_outputs_resumed".into(),
                message: format!(
                    "Pi's final answer omitted {names}; resuming its session supplied them."
                ),
                data: json!({"class": "pi.required_outputs_resumed", "resumed_outputs": missing}),
            };
    }
    if !corrected.is_empty() {
        result.diagnostics.push(AgentTaskDiagnostic {
            class: "pi.declared_outputs_corrected".into(),
            message: format!(
                "Pi's output(s) {} failed their contract; resuming its session corrected them.",
                corrected.join(", ")
            ),
            data: json!({
                "class": "pi.declared_outputs_corrected",
                "corrected_outputs": corrected,
                "rejections": rejected.iter().map(|(name, error)| json!({"output": name, "error": error})).collect::<Vec<_>>(),
            }),
        });
    }
    true
}

pub(super) fn write_rpc(
    out: &mut impl Write,
    kind: &str,
    id: &str,
    text: &str,
) -> std::io::Result<()> {
    writeln!(out, "{}", json!({"type": kind, "id": id, "message": text}))
}

pub(super) fn drive_input(
    mut stdin: impl Write,
    prompt: &str,
    mailbox: Option<&(std::path::PathBuf, String)>,
    stop: std::sync::mpsc::Receiver<()>,
    mut settled: impl FnMut(&mut usize) -> bool,
) {
    use homeboy_core::provider_input::transaction;
    if write_rpc(&mut stdin, "prompt", "initial", prompt).is_err() {
        return;
    }
    let mut offset = 0;
    loop {
        let done = settled(&mut offset);
        let messages = mailbox
            .map(|(root, id)| {
                transaction(root, id, |box_| {
                    Ok(if done {
                        box_.close()
                    } else {
                        std::mem::take(&mut box_.pending)
                    })
                })
            })
            .transpose()
            .unwrap_or_default()
            .unwrap_or_default();
        if done && messages.is_empty() {
            return;
        }
        for message in messages {
            // A message crossing the settled event starts one more turn in
            // this session instead of being stranded in an idle steer queue.
            let kind = if done { "prompt" } else { "steer" };
            if write_rpc(&mut stdin, kind, &message.id.to_string(), &message.text).is_err() {
                return;
            }
        }
        if !matches!(
            stop.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            return;
        }
    }
}

pub(super) fn rpc_settled(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|event| {
        event["type"] == "agent_settled"
            || (event["type"] == "response"
                && event["command"] == "prompt"
                && (event["success"] == false || event["data"]["disposition"] == "handled"))
    })
}

fn structured_answer(text: &str) -> Option<Value> {
    let mut candidates = vec![text.trim()];
    let mut rest = text;
    while let Some((_, after)) = rest.split_once("```") {
        let Some((block, after)) = after.split_once("```") else {
            break;
        };
        candidates.insert(
            0,
            block
                .strip_prefix("json")
                .or_else(|| block.strip_prefix("JSON"))
                .unwrap_or(block)
                .trim(),
        );
        rest = after;
    }
    candidates
        .into_iter()
        .filter(|s| s.len() <= 80 * 1024)
        .find_map(|s| {
            serde_json::from_str::<Value>(s)
                .ok()
                .filter(Value::is_object)
        })
}

pub(super) fn outcome(
    request: &Value,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    program: &str,
    cwd: Option<&Path>,
) -> AgentTaskOutcome {
    let mut events = 0;
    let mut invalid = 0;
    let mut turns = 0;
    let mut tools = 0;
    let mut tool_errors = 0;
    let mut final_message = Value::Null;
    let mut text = String::new();
    let mut retry = String::new();
    let mut usage = [0.0_f64; 6];
    let mut model_ms = 0.0;
    let mut tool_ms = 0.0;
    let mut tool_ms_by_name = std::collections::BTreeMap::<String, f64>::new();
    let mut bash_ms_by_command_class = std::collections::BTreeMap::<String, f64>::new();
    let mut bash_commands = std::collections::BTreeMap::<String, String>::new();
    let gates = super::verification::gates(request);
    for line in stdout.lines().filter(|s| !s.trim().is_empty()) {
        let event: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => {
                invalid += 1;
                continue;
            }
        };
        if !event.is_object() && !event.is_array() {
            continue;
        }
        events += 1;
        match event["type"].as_str().unwrap_or_default() {
            "turn_end" => turns += 1,
            "tool_execution_start" if event["toolName"] == "bash" => {
                if let (Some(id), Some(command)) = (
                    event["toolCallId"].as_str(),
                    event["args"]["command"].as_str(),
                ) {
                    bash_commands.insert(id.into(), command.into());
                }
            }
            "tool_execution_end" => {
                tools += 1;
                if event["isError"] == true {
                    tool_errors += 1;
                }
            }
            "auto_retry_end" if event["success"] == false => {
                retry = event["finalError"]
                    .as_str()
                    .unwrap_or("Automatic retry failed.")
                    .into()
            }
            "message_end" if event["message"]["role"] == "assistant" => {
                final_message = event["message"].clone();
                model_ms += final_message["durationMs"].as_f64().unwrap_or_default();
                for (index, key) in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"]
                    .iter()
                    .enumerate()
                {
                    usage[index] += final_message["usage"][key].as_f64().unwrap_or_default();
                }
                usage[5] += final_message["usage"]["cost"]["total"]
                    .as_f64()
                    .unwrap_or_default();
                let content = final_message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !content.trim().is_empty() {
                    text = content.trim().into();
                }
            }
            "message_end" if event["message"]["role"] == "toolResult" => {
                let duration = event["message"]["durationMs"].as_f64().unwrap_or_default();
                tool_ms += duration;
                if let Some(name) = event["message"]["toolName"].as_str() {
                    *tool_ms_by_name.entry(name.into()).or_default() += duration;
                    if name == "bash" {
                        let command = event["message"]["toolCallId"]
                            .as_str()
                            .and_then(|id| bash_commands.remove(id));
                        let class = super::verification::command_class(command.as_deref(), &gates);
                        *bash_ms_by_command_class.entry(class.into()).or_default() += duration;
                    }
                }
            }
            _ => {}
        }
    }
    let mut metadata = json!({"command": program, "cwd": cwd.map(|p| p.display().to_string()), "turns": turns, "model_ms": model_ms, "tool_ms": tool_ms, "tool_ms_by_name": tool_ms_by_name, "tool_calls": tools, "tool_errors": tool_errors,
        "exit_code": exit_code, "usage": {"input_tokens": usage[0], "output_tokens": usage[1], "cache_read_tokens": usage[2], "cache_write_tokens": usage[3], "total_tokens": usage[4], "cost_usd": (usage[5] * 1e6).round() / 1e6}});
    metadata["bash_ms_by_command_class"] = json!(bash_ms_by_command_class);
    for (source, target) in [
        ("provider", "provider"),
        ("model", "model"),
        ("stopReason", "stop_reason"),
    ] {
        if let Some(value) = final_message.get(source) {
            metadata[target] = value.clone();
        }
    }
    if invalid > 0 {
        metadata["invalid_event_lines"] = json!(invalid);
    }
    let mut result = AgentTaskOutcome {
        task_id: request["task_id"].as_str().unwrap_or_default().into(),
        metadata,
        ..Default::default()
    };
    let stop = final_message["stopReason"].as_str().unwrap_or_default();
    let (status, class, code, summary, diagnostic) = if exit_code != Some(0) {
        let tail = stderr
            .trim()
            .lines()
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        let reason = final_message["errorMessage"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(if !retry.is_empty() { &retry } else { &tail });
        let reason = if reason.is_empty() {
            format!("Pi exited with status {}.", exit_code.unwrap_or(-1))
        } else {
            reason.into()
        };
        (
            AgentTaskOutcomeStatus::Failed,
            "execution_failed",
            "agent_task.pi_failed",
            truncate_chars(&format!("Pi execution failed: {reason}"), 500, ""),
            Some(format!(
                "Pi exited with status {}. {reason}",
                exit_code.unwrap_or(-1)
            )),
        )
    } else if final_message.is_null() {
        (
            AgentTaskOutcomeStatus::ProviderError,
            "provider",
            "agent_task.pi_no_result",
            "Pi exited without producing an assistant message.".into(),
            Some(
                if events == 0 {
                    "Pi produced no RPC events."
                } else {
                    "Pi produced events but no completed assistant message."
                }
                .into(),
            ),
        )
    } else if stop == "error" || stop == "aborted" || !retry.is_empty() {
        let reason = final_message["errorMessage"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if !retry.is_empty() {
                    retry
                } else {
                    format!("Pi stopped with reason {stop}.")
                }
            });
        (
            AgentTaskOutcomeStatus::ProviderError,
            "provider",
            if stop == "aborted" {
                "agent_task.pi_aborted"
            } else {
                "agent_task.pi_model_error"
            },
            truncate_chars(&format!("Pi model request failed: {reason}"), 500, ""),
            Some(reason),
        )
    } else if stop == "length" {
        (
            AgentTaskOutcomeStatus::Failed,
            "execution_failed",
            "agent_task.pi_output_limit",
            "Pi stopped at the model output limit before finishing.".into(),
            Some("The final assistant message ended with stopReason \"length\".".into()),
        )
    } else {
        let declared = declarations(request);
        let answer = structured_answer(&text).unwrap_or(Value::Null);
        let values = if declared
            .iter()
            .any(|d| answer["outputs"].get(d["name"].as_str().unwrap()).is_some())
        {
            &answer["outputs"]
        } else {
            &answer
        };
        let mut outputs = serde_json::Map::new();
        let mut oversized = Vec::new();
        for d in &declared {
            let name = d["name"].as_str().unwrap();
            if let Some(value) = values.get(name) {
                if serde_json::to_vec(value).unwrap().len() <= 64 * 1024 {
                    outputs.insert(name.into(), value.clone());
                } else {
                    oversized.push(name);
                }
            }
        }
        let missing = declared
            .iter()
            .filter(|d| d["required"] == true && !outputs.contains_key(d["name"].as_str().unwrap()))
            .map(|d| d["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        if !outputs.is_empty() {
            result.outputs = Value::Object(outputs);
        }
        if !missing.is_empty() {
            result.diagnostics.push(AgentTaskDiagnostic {
                class: "pi.required_outputs_missing".into(),
                message: format!(
                    "Pi completed without required structured output(s): {}.",
                    missing.join(", ")
                ),
                data: json!({"class": "pi.required_outputs_missing", "missing_outputs": missing}),
            });
        }
        if !oversized.is_empty() {
            result.diagnostics.push(AgentTaskDiagnostic { class: "pi.declared_outputs_oversized".into(), message: format!("Pi emitted structured output(s) exceeding the size limit: {}.", oversized.join(", ")), data: json!({"class": "pi.declared_outputs_oversized", "oversized_outputs": oversized}) });
        }
        let summary = if !missing.is_empty() {
            format!(
                "Pi completed without required structured output(s): {}.",
                missing.join(", ")
            )
        } else {
            let paragraph = text.split("\n\n").next().unwrap_or_default().trim();
            if paragraph.is_empty() {
                "Pi completed the task.".into()
            } else if paragraph.chars().count() > 400 {
                format!("{}…", truncate_chars(paragraph, 399, ""))
            } else {
                paragraph.into()
            }
        };
        (
            if missing.is_empty() {
                AgentTaskOutcomeStatus::Succeeded
            } else {
                AgentTaskOutcomeStatus::Failed
            },
            "provider",
            if missing.is_empty() {
                ""
            } else {
                "agent_task.pi_required_outputs_missing"
            },
            summary,
            // A completed turn is no diagnostic: `metadata` keeps its counts.
            None,
        )
    };
    result.status = status;
    result.summary = Some(summary);
    if !code.is_empty() {
        result.failure_classification = Some(if class == "provider" {
            AgentTaskFailureClassification::Provider
        } else {
            AgentTaskFailureClassification::ExecutionFailed
        });
    }
    if let Some(message) = diagnostic {
        result.diagnostics.insert(
            0,
            AgentTaskDiagnostic {
                class: "provider".into(),
                message,
                data: json!({}),
            },
        );
    }
    result
}

pub(super) fn readiness(
    config: &Value,
    env: &[(String, String)],
    timeout: std::time::Duration,
    mode: Option<&str>,
) -> Result<ProviderReadinessInvocationResult, String> {
    let (program, _) = command(config)?;
    let program =
        super::runner_readiness::resolve_executable_candidate(&program).unwrap_or(program);
    let mut env = env.to_vec();
    if let Some(runtime_env) = config["runtime_env"].as_object() {
        env.extend(
            runtime_env
                .iter()
                .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.into()))),
        );
    }
    let timeout = config["readiness_timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .map(|ms| timeout.min(std::time::Duration::from_millis(ms)))
        .unwrap_or(timeout);
    let dir = agent_dir(config, &env);
    let model = config["model"].as_str().unwrap_or_default().trim();
    let started = std::time::Instant::now();
    let mut version = String::new();
    let mut listing = String::new();
    let mut probe_error = None;
    if mode != Some("capacity") {
        for (flag, output) in [("--version", &mut version), ("--list-models", &mut listing)] {
            match super::command_runner::run_pi_readiness_probe(
                &program,
                flag,
                &dir,
                &env,
                timeout.saturating_sub(started.elapsed()),
            ) {
                Ok(text) => *output = text,
                Err(error) => {
                    probe_error = Some(error);
                    break;
                }
            }
        }
    }
    let mut identity = json!({"runtime_id": "pi", "provider_id": "pi.agent-task-executor", "executable": program, "version": version.trim(), "model": model, "agent_dir": dir});
    if let Some(mode) = mode {
        identity["mode"] = json!(mode);
    }
    let cache_key = format!(
        "runtime-readiness:{}",
        homeboy_engine_primitives::content_hash::sha256_hex(
            &serde_json::to_vec(&identity).unwrap()
        )
    );
    identity["cache_key"] = json!(cache_key);
    let routes = listing
        .lines()
        .map(str::trim)
        .filter(|s| !s.to_ascii_lowercase().starts_with("provider "))
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            Some(format!("{}/{}", columns.next()?, columns.next()?))
        })
        .collect::<Vec<_>>();
    let (classification, reason, retryable, remediation) = if mode == Some("capacity") {
        (
            "ready",
            "capacity_not_published",
            false,
            "The selected provider publishes no plan usage endpoint; run the full readiness probe."
                .into(),
        )
    } else if let Some(super::command_runner::PiReadinessProbeError::ExecutableNotFound(
        executable,
    )) = &probe_error
    {
        ("deterministic_incompatibility", "executable_not_found", false, format!("Pi executable `{executable}` was not found; install it or set provider_config.command to an existing executable."))
    } else if let Some(error) = probe_error {
        ("transient_failure", "model_list_probe_interrupted", true, format!("Retry the bounded Pi model catalog probe; the local runtime process was temporarily unavailable. {error}"))
    } else if listing.to_ascii_lowercase().contains("no models available") || routes.is_empty() {
        ("auth_failure", "no_models_available", false, format!("Log in to a provider for Pi agent directory {dir}, or select an agent dir that has one via provider_config.pi_agent_dir or PI_CODING_AGENT_DIR."))
    } else if !model.is_empty() && !model.contains('/') {
        let candidates = routes
            .iter()
            .filter(|route| route.rsplit('/').next().unwrap_or_default().contains(model))
            .take(5)
            .cloned()
            .collect::<Vec<_>>();
        identity["candidates"] = json!(candidates);
        ("deterministic_incompatibility", "model_not_qualified", false, format!("Select a provider-qualified model available in Pi agent directory {dir}, for example {}.", candidates.join(", ")))
    } else if !model.is_empty() && !routes.iter().any(|route| route == model) {
        ("deterministic_incompatibility", "model_not_available", false, format!("Select a model available in Pi agent directory {dir}, or point PI_CODING_AGENT_DIR at an agent dir that provides {model}."))
    } else {
        ("ready", "", false, String::new())
    };
    Ok(ProviderReadinessInvocationResult {
        ready: classification == "ready",
        classification: classification.into(),
        retryable,
        remediation,
        reason: reason.into(),
        cache_key,
        identity,
        capacity: None,
        durable_identity: None,
    })
}
