use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::models::{ExtractionSource, MemoryCandidate, MemoryKind, SessionMessage};
use crate::review_normalize::normalize_review_text;

pub const PROMPT_TEMPLATE: &str = include_str!("../prompts/llm_extract.txt");

static JSON_ARRAY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\[.*\]").expect("valid json array regex"));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmInputMode {
    Argument,
    Stdin,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{message}")]
pub struct LlmExtractError {
    pub message: String,
}

impl LlmExtractError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmExtractItem {
    pub kind: MemoryKind,
    pub text: String,
    pub evidence_quote: String,
    pub confidence: f64,
    pub durable_suggestion: bool,
    pub message_index: i64,
}

pub trait LlmExtractBackend: Send + Sync {
    fn extract(
        &self,
        messages: &[SessionMessage],
        workspace_id: &str,
    ) -> Result<Vec<LlmExtractItem>, LlmExtractError>;
}

pub fn merge_llm_candidates(
    existing: &[MemoryCandidate],
    llm_candidates: &[MemoryCandidate],
) -> Vec<MemoryCandidate> {
    let mut seen_text: HashSet<String> = existing
        .iter()
        .map(|c| normalize_review_text(&c.text))
        .collect();
    let mut seen_ranges: HashSet<(MemoryKind, String, String, i64)> = existing
        .iter()
        .map(|c| {
            (
                c.kind,
                c.evidence.tool.clone(),
                c.evidence.session_id.clone(),
                c.evidence.message_start,
            )
        })
        .collect();

    let mut merged = Vec::new();
    for candidate in llm_candidates {
        let normalized = normalize_review_text(&candidate.text);
        if normalized.is_empty() || seen_text.contains(&normalized) {
            continue;
        }
        let key = (
            candidate.kind,
            candidate.evidence.tool.clone(),
            candidate.evidence.session_id.clone(),
            candidate.evidence.message_start,
        );
        if seen_ranges.contains(&key) {
            continue;
        }
        merged.push(candidate.clone());
        seen_text.insert(normalized);
        seen_ranges.insert(key);
    }
    merged
}

pub fn items_to_candidates(
    items: &[LlmExtractItem],
    messages: &[SessionMessage],
    workspace_id: &str,
) -> Vec<MemoryCandidate> {
    let by_index: HashMap<i64, &SessionMessage> =
        messages.iter().map(|msg| (msg.index, msg)).collect();
    let mut candidates = Vec::new();
    for item in items {
        let Some(message) = by_index.get(&item.message_index) else {
            continue;
        };
        let mut candidate = MemoryCandidate::new(
            item.kind,
            item.text.clone(),
            workspace_id.to_string(),
            message.raw_pointer.clone(),
            item.durable_suggestion,
        );
        candidate.extraction = ExtractionSource::Llm;
        candidate.confidence = Some(item.confidence);
        candidate.evidence_quote = Some(item.evidence_quote.clone());
        candidate.observed_at = message.timestamp;
        candidates.push(candidate);
    }
    candidates
}

pub fn parse_llm_extract_payload(raw: &str) -> Result<Vec<LlmExtractItem>, serde_json::Error> {
    let payload: Value = serde_json::from_str(raw)?;
    let Some(rows) = payload.as_array() else {
        return Ok(Vec::new());
    };
    let mut items = Vec::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let kind_str = value_to_py_str(obj.get("kind"));
        let Ok(kind) = MemoryKind::from_str(&kind_str) else {
            continue;
        };
        let text = value_to_py_str(obj.get("text")).trim().to_string();
        if text.is_empty() {
            continue;
        }
        let message_index = match obj.get("message_index") {
            None => 0,
            Some(val) => match value_to_int(val) {
                Some(idx) => idx,
                None => continue,
            },
        };
        let confidence = obj
            .get("confidence")
            .and_then(value_to_float)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let evidence_quote = value_to_py_str(obj.get("evidence_quote"))
            .trim()
            .to_string();
        let durable_suggestion = obj
            .get("durable_suggestion")
            .is_some_and(value_is_truthy);

        items.push(LlmExtractItem {
            kind,
            text,
            evidence_quote,
            confidence,
            durable_suggestion,
            message_index,
        });
    }
    Ok(items)
}

pub fn render_prompt(messages: &[SessionMessage], workspace_id: &str) -> String {
    let transcript = messages_for_prompt(messages);
    PROMPT_TEMPLATE
        .replace("{workspace_id}", workspace_id)
        .replace("{transcript}", &transcript)
}

pub fn extract_json_array(stdout: &str) -> String {
    match JSON_ARRAY_RE.find(stdout) {
        Some(m) => m.as_str().to_string(),
        None => stdout.trim().to_string(),
    }
}

fn messages_for_prompt(messages: &[SessionMessage]) -> String {
    messages
        .iter()
        .map(|msg| format!("[{}] {}: {}", msg.index, msg.role, msg.text))
        .collect::<Vec<_>>()
        .join("\n")
}

fn value_to_py_str(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn value_to_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_to_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Minimal POSIX-compatible shell splitter (mirrors `shlex.split`).
pub fn shlex_split(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_token = true;
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(inner);
                }
                if !closed {
                    return Err("No closing quotation".to_string());
                }
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        closed = true;
                        break;
                    }
                    if inner == '\\' {
                        if let Some(&next) = chars.peek() {
                            if matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                                chars.next();
                                if next != '\n' {
                                    current.push(next);
                                }
                                continue;
                            }
                        }
                    }
                    current.push(inner);
                }
                if !closed {
                    return Err("No closing quotation".to_string());
                }
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    if next != '\n' {
                        current.push(next);
                    }
                } else {
                    return Err("No escaped character".to_string());
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            c => {
                in_token = true;
                current.push(c);
            }
        }
    }

    if in_token {
        args.push(current);
    }
    Ok(args)
}

pub struct SubprocessLlmExtractBackend {
    command: String,
    timeout_seconds: u64,
    input_mode: LlmInputMode,
    strict: bool,
    last_error: Mutex<Option<String>>,
}

impl SubprocessLlmExtractBackend {
    pub fn new(
        command: Option<String>,
        timeout_seconds: u64,
        input_mode: LlmInputMode,
        strict: bool,
    ) -> Self {
        let cmd = command
            .or_else(|| std::env::var("SESSION2MEMORY_LLM_CMD").ok())
            .unwrap_or_default();
        Self {
            command: cmd,
            timeout_seconds,
            input_mode,
            strict,
            last_error: Mutex::new(None),
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_last_error(&self, error: Option<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = error;
    }

    fn build_argv(&self, prompt: &str) -> Result<Vec<String>, String> {
        let mut argv = shlex_split(&self.command)?;
        if argv.iter().any(|item| item == "{prompt}") {
            for item in &mut argv {
                if item == "{prompt}" {
                    *item = prompt.to_string();
                }
            }
            return Ok(argv);
        }
        if self.input_mode == LlmInputMode::Stdin {
            return Ok(argv);
        }
        argv.push(prompt.to_string());
        Ok(argv)
    }

    fn fail(&self, message: String) -> Result<Vec<LlmExtractItem>, LlmExtractError> {
        self.set_last_error(Some(message.clone()));
        if self.strict {
            Err(LlmExtractError::new(message))
        } else {
            Ok(Vec::new())
        }
    }
}

impl LlmExtractBackend for SubprocessLlmExtractBackend {
    fn extract(
        &self,
        messages: &[SessionMessage],
        workspace_id: &str,
    ) -> Result<Vec<LlmExtractItem>, LlmExtractError> {
        self.set_last_error(None);
        if self.command.trim().is_empty() {
            return self.fail("LLM extraction command is not configured".to_string());
        }
        let prompt = render_prompt(messages, workspace_id);
        let argv = match self.build_argv(&prompt) {
            Ok(a) if !a.is_empty() => a,
            Ok(_) => return self.fail("LLM extraction command is not configured".to_string()),
            Err(err) => return self.fail(format!("Invalid LLM extraction command: {err}")),
        };

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.input_mode == LlmInputMode::Stdin {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                return self.fail(format!("Failed to start LLM extraction command: {err}"));
            }
        };

        if self.input_mode == LlmInputMode::Stdin {
            if let Some(mut stdin) = child.stdin.take() {
                let bytes = prompt.into_bytes();
                thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                });
            }
        }

        let stdout_handle = child.stdout.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child.stderr.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        });

        let deadline = Instant::now() + Duration::from_secs(self.timeout_seconds);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return self.fail(format!(
                            "LLM extraction command timed out after {}s",
                            self.timeout_seconds
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    return self.fail(format!("LLM extraction command wait failed: {err}"));
                }
            }
        };

        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();

        if !status.success() {
            let code = status
                .code()
                .map_or_else(|| "unknown".to_string(), |c| c.to_string());
            let trimmed = stderr.trim();
            let detail = if trimmed.is_empty() {
                String::new()
            } else {
                format!(": {trimmed}")
            };
            return self.fail(format!(
                "LLM extraction command failed with exit code {code}{detail}"
            ));
        }

        let raw = extract_json_array(&stdout);
        if raw.is_empty() {
            return self.fail("LLM extraction command returned no JSON".to_string());
        }
        match parse_llm_extract_payload(&raw) {
            Ok(items) => Ok(items),
            Err(_) => self.fail("LLM extraction command returned invalid JSON".to_string()),
        }
    }
}
