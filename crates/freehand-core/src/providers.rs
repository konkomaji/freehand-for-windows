//! Model providers (OpenAI Responses HTTP+WS, OpenAI Chat Completions, Anthropic Messages) and transcript converters.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;
use uuid::Uuid;

use crate::auth;

pub const RESPONSES: &str = "openai-responses";
pub const ANTHROPIC: &str = "anthropic";
pub const CHAT: &str = "openai-chat";
pub const COPILOT: &str = "copilot";

pub const IMAGE_REMOVED: &str =
    "[harness] an attached image was removed because the API rejected it as invalid image data";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderKind {
    Responses,
    Anthropic,
    Chat,
    Copilot,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Responses => RESPONSES,
            Self::Anthropic => ANTHROPIC,
            Self::Chat => CHAT,
            Self::Copilot => COPILOT,
        }
    }

    pub fn from_name(name: &str) -> Self {
        match name {
            ANTHROPIC => Self::Anthropic,
            CHAT => Self::Chat,
            COPILOT => Self::Copilot,
            _ => Self::Responses,
        }
    }

    pub fn image_part_hint(&self) -> &'static str {
        match self {
            Self::Responses => "an input_image part",
            Self::Anthropic => "an image block",
            Self::Chat | Self::Copilot => "an image_url part",
        }
    }

    pub fn default_api_base(&self) -> &'static str {
        match self {
            Self::Responses => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Chat => "https://api.openai.com/v1",
            Self::Copilot => "",
        }
    }

    pub fn default_key_env(&self) -> &'static str {
        match self {
            Self::Responses | Self::Chat => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Copilot => "",
        }
    }
}

#[derive(Debug)]
pub enum ProviderError {
    HttpStatus {
        status: u16,
        body: String,
        retry_after: Option<f64>,
    },
    StreamFailure {
        code: Option<String>,
        body: String,
        retry_after: Option<f64>,
    },
    StreamInterrupted(String),
    StreamStalled(String),
    Network(String),
    Cancelled,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HttpStatus { status, body, .. } => {
                let msg = crate::agent::error_detail(body);
                write!(f, "HTTP {status}: {msg}")
            }
            Self::StreamFailure { code, body, .. } => {
                let msg = crate::agent::error_detail(body);
                match code.as_deref().filter(|c| !c.is_empty()) {
                    Some(c) => write!(f, "{msg} ({c})"),
                    None => write!(f, "{msg}"),
                }
            }
            Self::StreamInterrupted(s) => write!(f, "stream interrupted: {s}"),
            Self::StreamStalled(s) => write!(f, "stream stalled: {s}"),
            Self::Network(s) => write!(f, "network error: {s}"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for ProviderError {}

#[derive(Debug, Clone)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub invalid: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NormalizedResponse {
    pub output: Value,
    pub usage: Value,
    pub status: String,
    pub model: Option<String>,
    pub stop_reason: Option<String>,
    pub incomplete_details: Option<Value>,
    pub refusal: Option<Value>,
    pub steered_consumed: Vec<String>,
    /// Usage of the earlier responses of a steered WebSocket chain; each one was billed.
    pub earlier_usage: Vec<Value>,
    pub transport: &'static str,
}

#[derive(Debug, Clone)]
pub enum StreamSignal {
    TextDelta(String),
    ReasoningDelta(String),
    ReasoningStart,
    ReasoningDone,
    ItemDone,
    Completed,
    TransportFallback(String),
}

pub fn format_name(name: &str) -> &'static str {
    match name {
        ANTHROPIC => "Messages",
        CHAT => "Chat Completions",
        COPILOT => "Copilot",
        _ => "Responses",
    }
}

pub fn user_item_text(item: &Value) -> String {
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return String::new();
    }
    crate::compaction::text_of_content(item.get("content"))
}

pub fn assistant_said_item(kind: ProviderKind, text: &str) -> Value {
    match kind {
        ProviderKind::Responses => json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }]
        }),
        ProviderKind::Anthropic => json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": text }]
        }),
        ProviderKind::Chat | ProviderKind::Copilot => json!({
            "role": "assistant",
            "content": text
        }),
    }
}

pub type StreamCallback = Arc<dyn Fn(StreamSignal) + Send + Sync>;

/// Resolves deployment overrides (e.g. `"gw-gpt-6@team-a"` -> `"gw/gpt-6@team-a"`).
pub fn deployment(model: &str, accounts: Option<&Value>) -> String {
    let Some(map) = accounts.and_then(Value::as_object) else {
        return model.to_string();
    };
    for (prefix, acct) in map {
        if model.starts_with(prefix) {
            if let Some(a) = acct.as_str().filter(|s| !s.is_empty()) {
                let tail = &model[prefix.len()..];
                let clean = tail.split('@').next().unwrap_or(tail);
                return format!("{}{clean}@{a}", prefix.trim_end_matches('-'));
            }
        }
    }
    model.to_string()
}

/// Sniffs magic bytes of PNG/JPEG/GIF/WEBP so corrupted downloads never poison the transcript.
pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && &data[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if data.len() >= 3 && &data[..3] == b"\xff\xd8\xff" {
        return Some("image/jpeg");
    }
    if data.len() >= 6 && (&data[..6] == b"GIF87a" || &data[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

pub fn user_item(kind: ProviderKind, text: &str, images: &[(&str, &[u8])]) -> Value {
    match kind {
        ProviderKind::Responses => {
            let mut parts = vec![json!({ "type": "input_text", "text": text })];
            for (_, data) in images {
                let mime = image_mime(data).unwrap_or("image/png");
                parts.push(json!({
                    "type": "input_image",
                    "image_url": format!("data:{mime};base64,{}", B64.encode(data))
                }));
            }
            json!({ "type": "message", "role": "user", "content": parts })
        }
        ProviderKind::Anthropic => {
            let mut parts = vec![json!({ "type": "text", "text": text })];
            for (_, data) in images {
                let mime = image_mime(data).unwrap_or("image/png");
                parts.push(json!({
                    "type": "image",
                    "source": { "type": "base64", "media_type": mime, "data": B64.encode(data) }
                }));
            }
            json!({ "role": "user", "content": parts })
        }
        ProviderKind::Chat | ProviderKind::Copilot => {
            if images.is_empty() {
                json!({ "role": "user", "content": text })
            } else {
                let mut parts = vec![json!({ "type": "text", "text": text })];
                for (_, data) in images {
                    let mime = image_mime(data).unwrap_or("image/png");
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{mime};base64,{}", B64.encode(data)) }
                    }));
                }
                json!({ "role": "user", "content": parts })
            }
        }
    }
}

pub fn note_item(kind: ProviderKind, text: &str) -> Value {
    match kind {
        ProviderKind::Responses => json!({
            "type": "message",
            "role": "developer",
            "content": [{ "type": "input_text", "text": text }]
        }),
        ProviderKind::Anthropic => json!({
            "role": "user",
            "content": [{ "type": "text", "text": text }]
        }),
        ProviderKind::Chat | ProviderKind::Copilot => json!({
            "role": "user",
            "content": text
        }),
    }
}

pub fn tool_result_item(kind: ProviderKind, call_id: &str, output: &str) -> Value {
    match kind {
        ProviderKind::Responses => json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        }),
        ProviderKind::Anthropic => json!({
            "role": "user",
            "content": [{ "type": "tool_result", "tool_use_id": call_id, "content": output }]
        }),
        ProviderKind::Chat | ProviderKind::Copilot => json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": output
        }),
    }
}

/// Repairs incomplete tool calls in-place on crash/resume so every tool call has a matching result.
pub fn pair_calls(kind: ProviderKind, items: &mut Vec<Value>, error_text: &str) -> usize {
    match kind {
        ProviderKind::Responses => {
            let have: HashSet<String> = items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
                .filter_map(|i| i.get("call_id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect();
            let mut out = Vec::with_capacity(items.len());
            let mut pending: Vec<String> = Vec::new();
            let mut added = 0;
            for item in items.iter() {
                let it_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                if !pending.is_empty() && !matches!(it_type, "function_call" | "function_call_output") {
                    for cid in pending.drain(..) {
                        out.push(tool_result_item(kind, &cid, error_text));
                        added += 1;
                    }
                }
                out.push(item.clone());
                if it_type == "function_call" {
                    if let Some(cid) = item.get("call_id").and_then(Value::as_str) {
                        if !have.contains(cid) {
                            pending.push(cid.to_string());
                        }
                    }
                }
            }
            for cid in pending {
                out.push(tool_result_item(kind, &cid, error_text));
                added += 1;
            }
            *items = out;
            added
        }
        ProviderKind::Anthropic => {
            let mut answered: HashSet<String> = HashSet::new();
            for item in items.iter() {
                if item.get("role").and_then(Value::as_str) == Some("user") {
                    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                        for b in blocks {
                            if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                                if let Some(id) = b.get("tool_use_id").and_then(Value::as_str) {
                                    answered.insert(id.to_string());
                                }
                            }
                        }
                    }
                }
            }
            let mut out = Vec::with_capacity(items.len());
            let mut added = 0;
            for item in items.iter() {
                out.push(item.clone());
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                        let missing: Vec<Value> = blocks
                            .iter()
                            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                            .filter_map(|b| b.get("id").and_then(Value::as_str))
                            .filter(|id| !answered.contains(*id))
                            .map(|id| json!({ "type": "tool_result", "tool_use_id": id, "content": error_text }))
                            .collect();
                        if !missing.is_empty() {
                            added += missing.len();
                            out.push(json!({ "role": "user", "content": missing }));
                        }
                    }
                }
            }
            *items = out;
            added
        }
        ProviderKind::Chat | ProviderKind::Copilot => {
            let answered: HashSet<String> = items
                .iter()
                .filter(|i| i.get("role").and_then(Value::as_str) == Some("tool"))
                .filter_map(|i| i.get("tool_call_id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect();
            let mut out = Vec::with_capacity(items.len());
            let mut added = 0;
            for item in items.iter() {
                out.push(item.clone());
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                if !answered.contains(id) {
                                    out.push(tool_result_item(kind, id, error_text));
                                    added += 1;
                                }
                            }
                        }
                    }
                }
            }
            *items = out;
            added
        }
    }
}

pub fn digest_response(
    kind: ProviderKind,
    resp: &NormalizedResponse,
    keep_reasoning: bool,
) -> (Vec<Value>, Vec<ToolCallRequest>, String) {
    match kind {
        ProviderKind::Responses => {
            let mut kept = Vec::new();
            let mut calls = Vec::new();
            let mut text = String::new();
            for item in resp.output.as_array().into_iter().flatten() {
                match item.get("type").and_then(Value::as_str).unwrap_or("") {
                    "reasoning" => {
                        if keep_reasoning && item.get("encrypted_content").is_some() {
                            kept.push(item.clone());
                        }
                    }
                    "message" if item.get("role").and_then(Value::as_str) == Some("user") => {
                        kept.push(item.clone());
                    }
                    "message" => {
                        kept.push(json!({
                            "type": "message",
                            "role": item.get("role").and_then(Value::as_str).unwrap_or("assistant"),
                            "id": item.get("id"),
                            "content": item.get("content").cloned().unwrap_or_else(|| json!([]))
                        }));
                        if let Some(arr) = item.get("content").and_then(Value::as_array) {
                            for p in arr {
                                if matches!(p.get("type").and_then(Value::as_str), Some("text" | "output_text")) {
                                    if let Some(s) = p.get("text").and_then(Value::as_str) {
                                        text.push_str(s);
                                    }
                                }
                            }
                        }
                    }
                    "function_call" => {
                        kept.push(item.clone());
                        calls.push(ToolCallRequest {
                            call_id: item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            name: item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("bash")
                                .to_string(),
                            arguments: item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("{}")
                                .to_string(),
                            invalid: None,
                        });
                    }
                    _ => kept.push(item.clone()),
                }
            }
            (kept, calls, text)
        }
        ProviderKind::Anthropic => {
            let mut blocks = Vec::new();
            let mut calls = Vec::new();
            let mut text = String::new();
            let cut = matches!(resp.stop_reason.as_deref(), Some("max_tokens" | "refusal"));
            for b in resp.output.as_array().into_iter().flatten() {
                let kind_b = b.get("type").and_then(Value::as_str).unwrap_or("");
                if !keep_reasoning && matches!(kind_b, "thinking" | "redacted_thinking") {
                    continue;
                }
                blocks.push(b.clone());
                if kind_b == "text" {
                    if let Some(s) = b.get("text").and_then(Value::as_str) {
                        text.push_str(s);
                    }
                } else if kind_b == "tool_use" {
                    calls.push(ToolCallRequest {
                        call_id: b.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                        name: b.get("name").and_then(Value::as_str).unwrap_or("bash").to_string(),
                        arguments: serde_json::to_string(b.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".into()),
                        invalid: cut.then(|| "the response was cut off before this call was complete; it was not run".into()),
                    });
                }
            }
            let kept = if blocks.is_empty() {
                Vec::new()
            } else {
                vec![json!({ "role": "assistant", "content": blocks })]
            };
            (kept, calls, text)
        }
        ProviderKind::Chat | ProviderKind::Copilot => {
            let mut msg = resp.output.clone();
            if !keep_reasoning {
                if let Some(obj) = msg.as_object_mut() {
                    obj.remove("reasoning_content");
                    obj.remove("reasoning");
                    obj.remove("reasoning_details");
                }
            }
            let calls: Vec<ToolCallRequest> = msg
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|tc| {
                            let fn_obj = tc.get("function");
                            ToolCallRequest {
                                call_id: tc.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                                name: fn_obj
                                    .and_then(|f| f.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("bash")
                                    .to_string(),
                                arguments: fn_obj
                                    .and_then(|f| f.get("arguments"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("{}")
                                    .to_string(),
                                invalid: None,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            let text = match msg.get("content") {
                Some(Value::String(s)) => s.clone(),
                other => crate::compaction::text_of_content(other),
            };
            (vec![msg], calls, text)
        }
    }
}

pub fn strip_images(kind: ProviderKind, items: &mut [Value]) -> usize {
    let mut removed = 0;
    for item in items.iter_mut() {
        if let Some(arr) = item.get_mut("content").and_then(Value::as_array_mut) {
            for part in arr.iter_mut() {
                let t = part.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(t, "input_image" | "image_url" | "image") {
                    removed += 1;
                    let text_kind = match kind {
                        ProviderKind::Responses => "input_text",
                        _ => "text",
                    };
                    *part = json!({ "type": text_kind, "text": IMAGE_REMOVED });
                }
            }
        }
    }
    removed
}

pub fn strip_reasoning(kind: ProviderKind, items: &mut Vec<Value>) -> usize {
    match kind {
        ProviderKind::Responses => {
            let before = items.len();
            items.retain(|it| it.get("type").and_then(Value::as_str) != Some("reasoning"));
            before - items.len()
        }
        ProviderKind::Anthropic => {
            let mut removed = 0;
            for item in items.iter_mut() {
                if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(arr) = item.get_mut("content").and_then(Value::as_array_mut) {
                        let before = arr.len();
                        arr.retain(|b| {
                            !matches!(
                                b.get("type").and_then(Value::as_str),
                                Some("thinking" | "redacted_thinking")
                            )
                        });
                        removed += before - arr.len();
                    }
                }
            }
            removed
        }
        ProviderKind::Chat | ProviderKind::Copilot => {
            let mut removed = 0;
            for item in items.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    for k in ["reasoning_content", "reasoning", "reasoning_details"] {
                        if obj.remove(k).is_some() {
                            removed += 1;
                        }
                    }
                }
            }
            removed
        }
    }
}

/// Converts a transcript between provider formats (Responses <-> Chat <-> Anthropic) when switching models on a gateway.
pub fn convert_transcript(items: &[Value], from: ProviderKind, to: ProviderKind) -> Vec<Value> {
    if from == to {
        return items.to_vec();
    }
    let intermediate = match from {
        ProviderKind::Responses => items.to_vec(),
        ProviderKind::Chat | ProviderKind::Copilot => chat_to_responses(items),
        ProviderKind::Anthropic => anthropic_to_responses(items),
    };
    match to {
        ProviderKind::Responses => intermediate,
        ProviderKind::Chat | ProviderKind::Copilot => responses_to_chat(&intermediate),
        ProviderKind::Anthropic => responses_to_anthropic(&intermediate),
    }
}

pub fn chat_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
        if role == "tool" {
            out.push(json!({
                "type": "function_call_output",
                "call_id": it.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
                "output": match it.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    other => crate::compaction::text_of_content(other),
                }
            }));
        } else if role == "assistant" {
            let txt = match it.get("content") {
                Some(Value::String(s)) => s.clone(),
                other => crate::compaction::text_of_content(other),
            };
            if !txt.is_empty() {
                out.push(json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": txt }] }));
            }
            for tc in it.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                let fn_obj = tc.get("function");
                out.push(json!({
                    "type": "function_call",
                    "call_id": tc.get("id").and_then(Value::as_str).unwrap_or(""),
                    "name": fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("bash"),
                    "arguments": fn_obj.and_then(|f| f.get("arguments")).and_then(Value::as_str).unwrap_or("{}")
                }));
            }
        } else {
            let text = match it.get("content") {
                Some(Value::String(s)) => s.clone(),
                other => crate::compaction::text_of_content(other),
            };
            out.push(json!({
                "type": "message",
                "role": if role == "system" { "developer" } else { "user" },
                "content": [{ "type": "input_text", "text": text }]
            }));
        }
    }
    out
}

pub fn anthropic_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
        let blocks = it.get("content").and_then(Value::as_array);
        if role == "assistant" {
            let mut text_acc = String::new();
            let mut calls = Vec::new();
            for b in blocks.into_iter().flatten() {
                match b.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            text_acc.push_str(t);
                        }
                    }
                    "tool_use" => calls.push(json!({
                        "type": "function_call",
                        "call_id": b.get("id").and_then(Value::as_str).unwrap_or(""),
                        "name": b.get("name").and_then(Value::as_str).unwrap_or("bash"),
                        "arguments": serde_json::to_string(b.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".into())
                    })),
                    _ => {}
                }
            }
            if !text_acc.is_empty() {
                out.push(json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": text_acc }] }));
            }
            out.extend(calls);
        } else {
            let mut text_parts = Vec::new();
            for b in blocks.into_iter().flatten() {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    out.push(json!({
                        "type": "function_call_output",
                        "call_id": b.get("tool_use_id").and_then(Value::as_str).unwrap_or(""),
                        "output": match b.get("content") {
                            Some(Value::String(s)) => s.clone(),
                            other => crate::compaction::text_of_content(other),
                        }
                    }));
                } else if let Some(t) = b.get("text").and_then(Value::as_str) {
                    text_parts.push(json!({ "type": "input_text", "text": t }));
                }
            }
            if !text_parts.is_empty() {
                out.push(json!({ "type": "message", "role": "user", "content": text_parts }));
            }
        }
    }
    out
}

pub fn responses_to_chat(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        let kind = it.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "reasoning" {
            continue;
        }
        if kind == "function_call" {
            let tc = json!({
                "id": it.get("call_id").and_then(Value::as_str).unwrap_or(""),
                "type": "function",
                "function": {
                    "name": it.get("name").and_then(Value::as_str).unwrap_or("bash"),
                    "arguments": it.get("arguments").and_then(Value::as_str).unwrap_or("{}")
                }
            });
            if let Some(last) = out.last_mut().and_then(Value::as_object_mut) {
                if last.get("role").and_then(Value::as_str) == Some("assistant") {
                    last.entry("tool_calls")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                        .unwrap()
                        .push(tc);
                    continue;
                }
            }
            out.push(json!({ "role": "assistant", "content": "", "tool_calls": [tc] }));
        } else if kind == "function_call_output" {
            out.push(json!({
                "role": "tool",
                "tool_call_id": it.get("call_id").and_then(Value::as_str).unwrap_or(""),
                "content": it.get("output").and_then(Value::as_str).unwrap_or("")
            }));
        } else {
            let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
            let txt = crate::compaction::text_of_content(it.get("content"));
            out.push(json!({ "role": if role == "developer" { "user" } else { role }, "content": txt }));
        }
    }
    out
}

pub fn responses_to_anthropic(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        let kind = it.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "reasoning" {
            continue;
        }
        if kind == "function_call" {
            let args_val: Value = it
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            let block = json!({
                "type": "tool_use",
                "id": it.get("call_id").and_then(Value::as_str).unwrap_or(""),
                "name": it.get("name").and_then(Value::as_str).unwrap_or("bash"),
                "input": args_val
            });
            if let Some(last) = out.last_mut().and_then(Value::as_object_mut) {
                if last.get("role").and_then(Value::as_str) == Some("assistant") {
                    last.entry("content")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                        .unwrap()
                        .push(block);
                    continue;
                }
            }
            out.push(json!({ "role": "assistant", "content": [block] }));
        } else if kind == "function_call_output" {
            out.push(json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": it.get("call_id").and_then(Value::as_str).unwrap_or(""),
                    "content": it.get("output").and_then(Value::as_str).unwrap_or("")
                }]
            }));
        } else {
            let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
            let txt = crate::compaction::text_of_content(it.get("content"));
            out.push(json!({
                "role": if role == "assistant" { "assistant" } else { "user" },
                "content": [{ "type": "text", "text": txt }]
            }));
        }
    }
    out
}

/// The error with its causes: reqwest keeps "connection refused" or a certificate problem in `source()`.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        let text = s.to_string();
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        src = s.source();
    }
    out
}

/// A connection that still carries keep-alives gets this many times the silent one's limit, but not forever.
const KEEPALIVE_GRACE: u32 = 4;

/// The idle limits of one reply stream: `limit` without any byte, `limit * KEEPALIVE_GRACE` without reply data.
struct StallClock {
    limit: Duration,
    last_data: tokio::time::Instant,
}

impl StallClock {
    fn new(limit: Duration) -> Self {
        Self { limit, last_data: tokio::time::Instant::now() }
    }

    /// Counts `data` as progress unless it is only a keep-alive event.
    fn saw(&mut self, data: &str) {
        let compact: String = data.chars().take(60).filter(|c| !c.is_whitespace()).collect();
        if !compact.starts_with(r#"{"type":"ping""#) && !compact.starts_with(r#"{"type":"keepalive""#) {
            self.last_data = tokio::time::Instant::now();
        }
    }

    fn left(&self) -> Duration {
        (self.limit * KEEPALIVE_GRACE).saturating_sub(self.last_data.elapsed())
    }

    async fn next<S, T>(&self, stream: &mut S, what: &str) -> Result<Option<T>, ProviderError>
    where
        S: futures_util::Stream<Item = reqwest::Result<T>> + Unpin,
    {
        tokio::time::timeout(self.limit.min(self.left()), stream.next())
            .await
            .map_err(|_| ProviderError::StreamStalled(format!("{what} stalled")))?
            .transpose()
            .map_err(|e| ProviderError::StreamInterrupted(error_chain(&e)))
    }
}

/// Incremental SSE parser splitting blank-line separated events out of byte chunks. It buffers bytes, because a
/// chunk can end inside a multi-byte character.
#[derive(Default)]
struct SseBuffer {
    buf: Vec<u8>,
}

impl SseBuffer {
    fn feed(&mut self, chunk: &[u8]) -> Vec<(Option<String>, String)> {
        // A separator can start in the last three bytes of what was already searched.
        let mut from = self.buf.len().saturating_sub(3);
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((idx, sep_len)) = Self::separator(&self.buf, from) {
            let block = String::from_utf8_lossy(&self.buf[..idx]).into_owned();
            self.buf.drain(..idx + sep_len);
            from = 0;
            if let Some(ev) = Self::parse_block(&block) {
                out.push(ev);
            }
        }
        out
    }

    fn separator(buf: &[u8], from: usize) -> Option<(usize, usize)> {
        (from..buf.len()).find_map(|i| {
            if buf[i..].starts_with(b"\n\n") {
                Some((i, 2))
            } else if buf[i..].starts_with(b"\r\n\r\n") {
                Some((i, 4))
            } else {
                None
            }
        })
    }

    fn finish(&mut self) -> Option<(Option<String>, String)> {
        let block = std::mem::take(&mut self.buf);
        Self::parse_block(&String::from_utf8_lossy(&block))
    }

    fn parse_block(block: &str) -> Option<(Option<String>, String)> {
        let mut event = None;
        let mut data = Vec::new();
        for raw in block.lines() {
            let line = raw.trim_end_matches('\r');
            if line.starts_with(':') || line.is_empty() {
                continue;
            }
            if let Some((field, rest)) = line.split_once(':') {
                let val = rest.strip_prefix(' ').unwrap_or(rest);
                if field == "event" {
                    event = Some(val.to_string());
                } else if field == "data" {
                    data.push(val.to_string());
                }
            }
        }
        if data.is_empty() {
            None
        } else {
            Some((event, data.join("\n")))
        }
    }
}

/// Configuration passed into `send_model_call`.
pub struct CallParams<'a> {
    pub kind: ProviderKind,
    pub model: &'a str,
    pub api_base: &'a str,
    pub token: Option<&'a str>,
    pub auth_mode: &'a str,
    pub is_chatgpt_plan: bool,
    pub session_id: &'a str,
    pub prompt: &'a str,
    pub items: &'a [Value],
    pub tools: &'a [Value],
    pub stream: bool,
    pub prompt_cache_key: bool,
    pub reasoning_effort: &'a str,
    pub reasoning_summary: Option<&'a str>,
    pub service_tier: Option<&'a str>,
    pub max_output_tokens: Option<u64>,
    pub parallel_tool_calls: bool,
    pub accounts: Option<&'a Value>,
    pub send_reasoning: Option<&'a Value>,
    pub request_extra: Option<&'a Value>,
    pub stream_idle_timeout_ms: u64,
    pub steerable: bool,
    pub ws_disabled: bool,
    pub on_stream: Option<StreamCallback>,
    pub cancel: Arc<AtomicBool>,
    pub steer_rx: Option<Arc<Mutex<Vec<String>>>>,
}

pub fn build_responses_body(p: &CallParams<'_>) -> Value {
    let sendable: Vec<Value> = p
        .items
        .iter()
        .filter(|it| {
            !(it.get("type").and_then(Value::as_str) == Some("reasoning")
                && it.get("encrypted_content").is_none())
        })
        .map(|it| {
            let t = it.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(t, "message" | "reasoning" | "function_call") {
                if let Some(obj) = it.as_object() {
                    let mut cleaned = obj.clone();
                    cleaned.remove("id");
                    return Value::Object(cleaned);
                }
            }
            it.clone()
        })
        .collect();

    let mut reasoning = json!({
        "effort": if p.reasoning_effort.is_empty() { "medium" } else { p.reasoning_effort }
    });
    if let Some(sum) = p.reasoning_summary {
        reasoning["summary"] = json!(sum);
    }

    let mut body = json!({
        "model": deployment(p.model, p.accounts),
        "instructions": p.prompt,
        "input": sendable,
        "parallel_tool_calls": p.parallel_tool_calls,
        "reasoning": reasoning,
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "stream": p.stream || p.is_chatgpt_plan,
    });
    if !p.tools.is_empty() {
        body["tools"] = json!(p.tools);
    }
    if let Some(tier) = p.service_tier {
        body["service_tier"] = json!(tier);
    }
    if p.prompt_cache_key {
        body["prompt_cache_key"] = json!(p.session_id);
    }
    if let Some(max_tok) = p.max_output_tokens {
        if !p.is_chatgpt_plan {
            body["max_output_tokens"] = json!(max_tok);
        }
    }
    body
}

pub fn build_chat_body(p: &CallParams<'_>, no_stream_options: bool) -> Value {
    let host = Url::parse(p.api_base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    let slug = p
        .model
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .to_string();

    let interleaved_re = Regex::new(r"^(?:deepseek-(?:reasoner|r\d|v3\.2|v[4-9]|flash)|kimi-k[2-9]|glm-(?:4\.[5-9]|[5-9])|minimax-m[2-9]|qwen[3-9]|qwq)").unwrap();
    let interleaved = host.contains("deepseek.com")
        || host.contains("moonshot.")
        || host.contains("kimi.")
        || host.contains("bigmodel.cn")
        || host.contains("z.ai")
        || host.contains("minimax")
        || host.contains("aliyuncs.com")
        || host.contains("qwencloud.com")
        || interleaved_re.is_match(&slug)
        || host.contains("openrouter.ai");

    let fill_empty = host.ends_with("deepseek.com")
        || host.ends_with("moonshot.ai")
        || host.ends_with("moonshot.cn")
        || host.ends_with("kimi.ai")
        || host.ends_with("kimi.com")
        || host.ends_with("bigmodel.cn")
        || host.ends_with("z.ai")
        || Regex::new(r"^(?:deepseek-(?:reasoner|r\d|v[4-9])|kimi-k[2-9]|glm-)")
            .unwrap()
            .is_match(&slug);

    let send_reasoning = match p.send_reasoning {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) if matches!(s.as_str(), "on" | "true" | "always") => true,
        Some(Value::String(s)) if matches!(s.as_str(), "off" | "false" | "never") => false,
        _ => interleaved,
    };

    let mut messages = vec![json!({ "role": "system", "content": p.prompt })];
    for item in p.items {
        let mut cloned = item.clone();
        if let Some(obj) = cloned.as_object_mut() {
            let role = obj.get("role").and_then(Value::as_str).unwrap_or("").to_string();
            if let Some(parts) = obj.get_mut("content").and_then(Value::as_array_mut) {
                parts.iter_mut().for_each(repair_chat_part);
            }
            if role == "tool" && obj.get("content").is_some_and(Value::is_array) {
                // Gateways want a string here; the transcript keeps what the model wrote.
                let text = crate::compaction::text_of_content(obj.get("content"));
                obj.insert("content".into(), json!(text));
            }
            if role == "assistant" {
                if !send_reasoning {
                    obj.remove("reasoning_content");
                    obj.remove("reasoning");
                    obj.remove("reasoning_details");
                } else if fill_empty
                    && obj.get("tool_calls").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
                    && !obj.contains_key("reasoning_content")
                {
                    let text = obj.get("reasoning").and_then(Value::as_str).unwrap_or("").to_string();
                    obj.insert("reasoning_content".into(), json!(text));
                }
                let has = |k: &str| {
                    obj.get(k).is_some_and(|v| match v {
                        Value::Null => false,
                        Value::String(s) => !s.is_empty(),
                        Value::Array(a) => !a.is_empty(),
                        _ => true,
                    })
                };
                if !["content", "tool_calls", "reasoning_content", "reasoning", "reasoning_details"].iter().any(|k| has(k)) {
                    continue; // nothing to send (a cut-off reply); most APIs reject it
                }
                if obj.get("content").is_none_or(Value::is_null) {
                    obj.insert("content".into(), json!(""));
                }
            }
        }
        messages.push(cloned);
    }

    let chat_tools: Vec<Value> = p
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t["name"],
                    "description": t["description"],
                    "parameters": t["parameters"]
                }
            })
        })
        .collect();

    let mut body = json!({
        "model": deployment(p.model, p.accounts),
        "messages": messages,
        "stream": p.stream,
    });
    if !chat_tools.is_empty() {
        body["tools"] = json!(chat_tools);
    }
    if p.stream && !no_stream_options {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if let Some(max_tok) = p.max_output_tokens {
        let key = if slug.starts_with("o1")
            || slug.starts_with("o3")
            || slug.starts_with("o4")
            || slug.starts_with("gpt-5")
            || slug.starts_with("gpt-6")
        {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[key] = json!(max_tok);
    }
    apply_chat_effort(&mut body, p.reasoning_effort, &host, &slug);
    if let Some(extra) = p.request_extra.and_then(Value::as_object) {
        if let Some(bobj) = body.as_object_mut() {
            for (k, v) in extra {
                bobj.insert(k.clone(), v.clone());
            }
        }
    }
    body
}

/// Repairs content parts the model wrote in another API's shape. Only the request changes, not the transcript.
fn repair_chat_part(part: &mut Value) {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let fixed = match kind.as_str() {
        "input_text" | "output_text" if part["text"].is_string() => json!({ "type": "text", "text": part["text"] }),
        "image_url" if part["image_url"]["url"].as_str().is_some_and(|u| !u.is_empty()) => return,
        "image_url" | "input_image" | "image" => {
            let src = &part["source"];
            let mut detail = part["detail"].clone();
            let mut raw = if kind != "image" {
                part["image_url"].clone()
            } else if src["type"] == "url" {
                src["url"].clone()
            } else if let (Some(mime), Some(data)) = (src["media_type"].as_str(), src["data"].as_str()) {
                json!(format!("data:{mime};base64,{data}"))
            } else {
                Value::Null
            };
            // Models sometimes paste an entire image block into its own image_url field.
            while raw.is_object() {
                if raw["detail"].is_string() {
                    detail = raw["detail"].clone();
                }
                let key = if raw["url"].as_str().is_some_and(|u| !u.is_empty()) { "url" } else { "image_url" };
                raw = raw[key].clone();
            }
            if raw.as_str().is_some_and(|u| !u.is_empty()) {
                let mut url = json!({ "url": raw });
                if matches!(detail.as_str(), Some("auto" | "low" | "high")) {
                    url["detail"] = detail;
                }
                json!({ "type": "image_url", "image_url": url })
            } else {
                json!({ "type": "text", "text": "[harness] image not sent: missing or invalid image URL or source." })
            }
        }
        _ => return,
    };
    let cache = part.get("cache_control").cloned();
    *part = fixed;
    if let Some(c) = cache {
        part["cache_control"] = c;
    }
}

/// Applies provider-native reasoning/thinking fields matching official `providers.py::_chat_effort`.
fn apply_chat_effort(body: &mut Value, effort: &str, host: &str, slug: &str) {
    if effort.is_empty() {
        return;
    }
    let off = matches!(effort, "none" | "off");
    if host.contains("openrouter.ai") {
        body["reasoning"] = json!({ "effort": if off { "none" } else { effort } });
        return;
    }
    if host.ends_with(".mistral.ai") && slug.starts_with("deepseek-v4") {
        body["reasoning_effort"] = json!(if off { "none" } else { effort });
        return;
    }
    if host.ends_with("deepseek.com")
        || slug.starts_with("deepseek-reasoner")
        || slug.starts_with("deepseek-v3.2")
        || slug.starts_with("deepseek-v4")
    {
        if off {
            body["thinking"] = json!({ "type": "disabled" });
        } else {
            body["thinking"] = json!({ "type": "enabled" });
            if slug.starts_with("deepseek-v4") || slug.starts_with("deepseek-flash") {
                body["reasoning_effort"] = json!(effort);
            }
        }
        return;
    }
    if host.ends_with("moonshot.ai")
        || host.ends_with("moonshot.cn")
        || host.ends_with("kimi.ai")
        || host.ends_with("kimi.com")
        || slug.starts_with("kimi-k2")
        || slug.starts_with("kimi-k3")
    {
        if slug.starts_with("kimi-k3") {
            if !off {
                body["reasoning_effort"] = json!(effort);
            }
        } else if slug.starts_with("kimi-k2.7") {
            body["thinking"] = json!({ "type": "enabled" });
        } else if slug.starts_with("kimi-k2.5") || slug.starts_with("kimi-k2.6") {
            body["thinking"] = json!({ "type": if off { "disabled" } else { "enabled" } });
        }
        return;
    }
    if host.ends_with("bigmodel.cn")
        || host.ends_with("z.ai")
        || slug.starts_with("glm-4.5")
        || slug.starts_with("glm-4.6")
        || slug.starts_with("glm-4.7")
        || slug.starts_with("glm-5")
    {
        let glm_53_plus = Regex::new(r"glm-(?:5\.[3-9]|[6-9])").unwrap().is_match(slug);
        if glm_53_plus {
            body["thinking"] = json!({ "type": "enabled" });
            if !off {
                body["reasoning_effort"] = json!(effort);
            }
        } else if slug.starts_with("glm-5.2") && !off {
            body["thinking"] = json!({ "type": "enabled" });
            body["reasoning_effort"] = json!(effort);
        } else {
            body["thinking"] = json!({ "type": if off { "disabled" } else { "enabled" } });
        }
        return;
    }
    if slug == "minimax-m4" && matches!(host, "api.minimax.io" | "api.minimax.cn" | "api.minimaxi.com") {
        if matches!(effort, "low" | "medium" | "high" | "xhigh" | "max") {
            body["reasoning_effort"] = json!(effort);
        }
        return;
    }
    if host.ends_with("minimax.io")
        || host.ends_with("minimax.cn")
        || host.ends_with("minimaxi.com")
        || slug.starts_with("minimax-m2")
        || slug.starts_with("minimax-m3")
    {
        if slug.starts_with("minimax-m3.1") {
            if !off {
                body["reasoning_effort"] = json!(effort);
            }
        } else if slug.starts_with("minimax-m3") {
            body["thinking"] = json!({ "type": if off { "disabled" } else { "adaptive" } });
        }
        return;
    }
    if host.ends_with("aliyuncs.com") || host.ends_with("qwencloud.com") {
        if off {
            body["enable_thinking"] = json!(false);
        } else {
            body["enable_thinking"] = json!(true);
            if slug.starts_with("qwen3.8") || slug.starts_with("qwen4") {
                body["reasoning_effort"] = json!(effort);
            }
        }
        return;
    }
    if host.ends_with("mistral.ai")
        || slug.starts_with("mistral-large-4")
        || slug.starts_with("mistral-medium-26")
        || slug.starts_with("mistral-medium-3")
    {
        if slug.starts_with("mistral-large-4") {
            if !off {
                body["reasoning_effort"] = json!(effort);
            }
        } else if slug.starts_with("mistral-medium-26") || slug.starts_with("mistral-medium-3") {
            body["reasoning_effort"] = json!(if off { "none" } else { effort });
        }
        return;
    }
    if host.ends_with("groq.com") && (slug.starts_with("gpt-oss") || slug.starts_with("qwen3")) {
        if off {
            if slug.starts_with("qwen3") {
                body["reasoning_effort"] = json!("none");
            }
        } else {
            body["reasoning_effort"] = json!(effort);
        }
        return;
    }
    let google_host = host.contains("generativelanguage.googleapis.com");
    if (google_host
        || slug.starts_with("gemini-2.5")
        || slug.starts_with("gemini-3")
        || slug.starts_with("gemini-4")
        || slug.starts_with("o1")
        || slug.starts_with("o3")
        || slug.starts_with("o4")
        || slug.starts_with("gpt-5")
        || slug.starts_with("gpt-6")
        || slug.starts_with("grok-3-mini")
        || slug.starts_with("grok-4")
        || slug.starts_with("qwen3")
        || slug.starts_with("qwen4"))
        && !(off && google_host)
    {
        body["reasoning_effort"] = json!(effort);
    }
}

pub fn build_anthropic_body(p: &CallParams<'_>) -> Value {
    let mut messages = Vec::new();
    for item in p.items {
        // The model may write a message's content as a plain string, which the API accepts as one text block.
        let as_block = item
            .get("content")
            .and_then(Value::as_str)
            .map(|s| vec![json!({ "type": "text", "text": s })]);
        if let Some(blocks) = as_block.as_ref().or_else(|| item.get("content").and_then(Value::as_array)) {
            let kept: Vec<Value> = blocks
                .iter()
                .filter(|b| match b.get("type").and_then(Value::as_str) {
                    Some("thinking") => b.get("signature").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
                    Some("redacted_thinking") => b.get("data").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
                    Some("text") => b.get("text").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
                    _ => true,
                })
                .cloned()
                .collect();
            if kept.is_empty() {
                continue;
            }
            let mut m = item.clone();
            m["content"] = Value::Array(kept);
            // Coalesce consecutive user tool_result messages
            let is_res = m.get("role").and_then(Value::as_str) == Some("user")
                && m.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")));
            let prev_res = messages.last().and_then(|prev: &Value| {
                (prev.get("role").and_then(Value::as_str) == Some("user")).then_some(prev)
            }).and_then(|prev| prev.get("content").and_then(Value::as_array))
                .is_some_and(|arr| arr.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")));
            if is_res && prev_res {
                if let Some(last_arr) = messages.last_mut().and_then(|v| v.get_mut("content")).and_then(Value::as_array_mut) {
                    last_arr.extend(m["content"].as_array().cloned().unwrap_or_default());
                    continue;
                }
            }
            messages.push(m);
        }
    }

    let tools: Vec<Value> = p
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t["name"],
                "description": t["description"],
                "input_schema": t["parameters"],
            })
        })
        .collect();

    let max_tok = p.max_output_tokens.unwrap_or(128_000);
    let mut body = json!({
        "model": deployment(p.model, p.accounts),
        "max_tokens": max_tok,
        "system": p.prompt,
        "messages": messages,
        "stream": p.stream,
        "cache_control": { "type": "ephemeral" },
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    let eff = p.reasoning_effort;
    if matches!(eff, "none" | "off") {
        body["thinking"] = json!({ "type": "disabled" });
    } else if !eff.is_empty() {
        let mut thinking = json!({ "type": "adaptive" });
        if p.reasoning_summary.is_some() {
            thinking["display"] = json!("summarized");
        }
        body["thinking"] = thinking;
        body["output_config"] = json!({ "effort": eff });
    }
    if !p.parallel_tool_calls {
        body["tool_choice"] = json!({ "type": "auto", "disable_parallel_tool_use": true });
    }
    body
}

/// Sends one live model call over HTTP/SSE (or WS with HTTP fallback for `openai-responses`).
pub async fn send_model_call(p: &CallParams<'_>) -> Result<NormalizedResponse, ProviderError> {
    if p.cancel.load(Ordering::SeqCst) {
        return Err(ProviderError::Cancelled);
    }
    let timeout = Duration::from_millis(p.stream_idle_timeout_ms.max(1000));
    let client = auth::shared_http_client().map_err(|e| config_error(&e.to_string()))?;
    let call = async {
        match p.kind {
            ProviderKind::Responses => send_responses(&client, p, timeout).await,
            ProviderKind::Chat => send_chat(&client, p, timeout).await,
            ProviderKind::Anthropic => send_anthropic(&client, p, timeout).await,
            ProviderKind::Copilot => Err(config_error("GitHub Copilot is not available in this port of Freehand")),
        }
    };
    // Dropping the call closes its connection, so a cancel also works while the service sends nothing.
    tokio::select! {
        res = call => res,
        _ = cancelled(&p.cancel) => Err(ProviderError::Cancelled),
    }
}

fn send_error(e: reqwest::Error) -> ProviderError {
    let text = error_chain(&e);
    if e.is_builder() {
        config_error(&format!("{text}; check api_base"))
    } else {
        ProviderError::Network(text)
    }
}

/// A problem on this machine that a retry cannot fix.
fn config_error(message: &str) -> ProviderError {
    ProviderError::HttpStatus {
        status: 400,
        body: json!({ "error": { "message": message } }).to_string(),
        retry_after: None,
    }
}

async fn cancelled(flag: &AtomicBool) {
    while !flag.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The request body a call sends, and the field that holds the conversation. For the call trace.
pub fn request_body(p: &CallParams<'_>) -> (Value, &'static str) {
    match p.kind {
        ProviderKind::Responses => (build_responses_body(p), "input"),
        ProviderKind::Anthropic => (build_anthropic_body(p), "messages"),
        ProviderKind::Chat | ProviderKind::Copilot => (build_chat_body(p, false), "messages"),
    }
}

fn proxy_or_custom_ca_configured() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "SSL_CERT_FILE",
    ]
    .iter()
    .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

fn should_use_ws_with_proxy(p: &CallParams<'_>, has_proxy_or_ca: bool) -> bool {
    if !p.steerable || p.ws_disabled || has_proxy_or_ca {
        return false;
    }
    if p.auth_mode != "none" && p.token.is_none() {
        return false;
    }
    let host = Url::parse(p.api_base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let slug = p.model.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    let re = Regex::new(r"^gpt-(?:[6-9]|\d{2,})(?:[.\-]|$)").unwrap();
    host == "api.openai.com" && re.is_match(&slug)
}

fn should_use_ws(p: &CallParams<'_>) -> bool {
    should_use_ws_with_proxy(p, proxy_or_custom_ca_configured())
}

fn is_ws_transport_fallback_err(err: &ProviderError) -> bool {
    match err {
        ProviderError::Network(_) | ProviderError::StreamInterrupted(_) | ProviderError::StreamStalled(_) => true,
        ProviderError::HttpStatus { status, .. } => matches!(status, 403 | 404 | 405 | 426 | 501 | 502),
        ProviderError::StreamFailure { .. } | ProviderError::Cancelled => false,
    }
}

fn brief_transport_reason(err: &ProviderError) -> String {
    match err {
        ProviderError::HttpStatus { status, .. } => format!("WebSocket upgrade HTTP {status}"),
        ProviderError::StreamStalled(_) => "WebSocket stream stalled".into(),
        ProviderError::StreamInterrupted(msg) | ProviderError::Network(msg) => {
            if msg.contains("Connection reset") {
                "connection reset".into()
            } else {
                msg.chars().take(120).collect()
            }
        }
        _ => err.to_string(),
    }
}

async fn send_responses(
    client: &reqwest::Client,
    p: &CallParams<'_>,
    idle_timeout: Duration,
) -> Result<NormalizedResponse, ProviderError> {
    let body = build_responses_body(p);
    let url = format!("{}/responses", p.api_base.trim_end_matches('/'));
    let mut ws_fell_back = false;

    if should_use_ws(p) {
        match send_responses_ws(&url, p, &body, idle_timeout).await {
            Ok(res) => return Ok(res),
            Err(e) if !is_ws_transport_fallback_err(&e) => return Err(e),
            Err(e) => {
                ws_fell_back = true;
                let reason = brief_transport_reason(&e);
                if let Some(cb) = &p.on_stream {
                    cb(StreamSignal::TransportFallback(format!(
                        "Switched to HTTP SSE streaming ({reason})"
                    )));
                }
            }
        }
    }

    let mut req = client.post(&url).json(&body);
    if let Some(tok) = p.token {
        req = req.bearer_auth(tok);
        if p.auth_mode != "chatgpt" && p.api_base.to_ascii_lowercase().contains(".openai.azure.com") {
            req = req.header("api-key", tok);
        }
    }
    if p.prompt_cache_key {
        if let Ok(uid) = Uuid::parse_str(p.session_id) {
            req = req.header("session_id", uid.to_string());
        } else {
            req = req.header("session_id", p.session_id);
        }
    }

    let resp = tokio::time::timeout(idle_timeout, req.send())
        .await
        .map_err(|_| ProviderError::StreamStalled("HTTP response headers timed out".into()))?
        .map_err(send_error)?;
    let status = resp.status();
    let retry_after = parse_retry_after(resp.headers());
    if !status.is_success() {
        let txt = resp.text().await.unwrap_or_default();
        return Err(ProviderError::HttpStatus {
            status: status.as_u16(),
            body: txt,
            retry_after,
        });
    }

    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if ctype.contains("event-stream") || (body["stream"] == Value::Bool(true) && !ctype.contains("json")) {
        let mut sse = SseBuffer::default();
        let mut stream = resp.bytes_stream();
        let mut items: Vec<(usize, Value)> = Vec::new();
        let mut clock = StallClock::new(idle_timeout);
        while let Some(chunk) = clock.next(&mut stream, "the response stream").await? {
            for (_ev, data) in sse.feed(&chunk) {
                clock.saw(&data);
                if data.trim() == "[DONE]" {
                    break;
                }
                if let Some(mut done) = handle_responses_event(&data, &mut items, p.on_stream.as_ref())? {
                    if ws_fell_back {
                        done.transport = "http-fallback";
                    }
                    return Ok(done);
                }
            }
        }
        if let Some((_, data)) = sse.finish() {
            if data.trim() != "[DONE]" {
                if let Some(mut done) = handle_responses_event(&data, &mut items, p.on_stream.as_ref())? {
                    if ws_fell_back {
                        done.transport = "http-fallback";
                    }
                    return Ok(done);
                }
            }
        }
        Err(ProviderError::StreamInterrupted(
            "the stream ended before response.completed".into(),
        ))
    } else {
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ProviderError::StreamInterrupted(error_chain(&e)))?;
        if let Some(err) = val.get("error").filter(|e| !e.is_null()) {
            return Err(ProviderError::StreamFailure {
                code: err.get("code").and_then(Value::as_str).map(ToOwned::to_owned),
                body: val.to_string(),
                retry_after,
            });
        }
        Ok(NormalizedResponse {
            output: val.get("output").cloned().unwrap_or_else(|| json!([])),
            usage: val.get("usage").cloned().unwrap_or_else(|| json!({})),
            status: val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string(),
            model: val.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
            stop_reason: None,
            incomplete_details: val.get("incomplete_details").filter(|v| !v.is_null()).cloned(),
            refusal: val.get("refusal").filter(|v| !v.is_null()).cloned(),
            steered_consumed: Vec::new(),
            earlier_usage: Vec::new(),
            transport: if ws_fell_back { "http-fallback" } else { "http" },
        })
    }
}

fn handle_responses_event(
    data: &str,
    items: &mut Vec<(usize, Value)>,
    on_stream: Option<&StreamCallback>,
) -> Result<Option<NormalizedResponse>, ProviderError> {
    let Ok(d) = serde_json::from_str::<Value>(data) else {
        return Ok(None);
    };
    let kind = d.get("type").and_then(Value::as_str).unwrap_or("");
    if let Some(cb) = on_stream {
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = d.get("delta").and_then(Value::as_str) {
                    cb(StreamSignal::TextDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_part.added" => cb(StreamSignal::ReasoningStart),
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = d.get("delta").and_then(Value::as_str) {
                    cb(StreamSignal::ReasoningDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_part.done" => cb(StreamSignal::ReasoningDone),
            "response.output_item.done" => cb(StreamSignal::ItemDone),
            "response.completed" | "response.incomplete" => cb(StreamSignal::Completed),
            _ => {}
        }
    }
    match kind {
        "response.output_item.done" => {
            if let Some(item) = d.get("item") {
                let idx = d.get("output_index").and_then(Value::as_u64).unwrap_or(items.len() as u64) as usize;
                items.push((idx, item.clone()));
            }
            Ok(None)
        }
        "response.completed" | "response.incomplete" => {
            let mut resp = d.get("response").cloned().unwrap_or_else(|| json!({}));
            if !items.is_empty() {
                items.sort_by_key(|(idx, _)| *idx);
                resp["output"] = Value::Array(items.iter().map(|(_, v)| v.clone()).collect());
            }
            Ok(Some(NormalizedResponse {
                output: resp.get("output").cloned().unwrap_or_else(|| json!([])),
                usage: resp.get("usage").cloned().unwrap_or_else(|| json!({})),
                status: resp
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
                    .to_string(),
                model: resp.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
                stop_reason: None,
                incomplete_details: resp.get("incomplete_details").filter(|v| !v.is_null()).cloned(),
                refusal: resp.get("refusal").filter(|v| !v.is_null()).cloned(),
                steered_consumed: Vec::new(),
            earlier_usage: Vec::new(),
                transport: "http",
            }))
        }
        "response.failed" => {
            let err = d.get("response").and_then(|r| r.get("error")).cloned().unwrap_or_else(|| json!({}));
            Err(ProviderError::StreamFailure {
                code: err.get("code").and_then(Value::as_str).map(ToOwned::to_owned),
                body: json!({ "error": err }).to_string(),
                retry_after: None,
            })
        }
        "error" => Err(ProviderError::StreamFailure {
            code: d
                .get("code")
                .or_else(|| d.get("error").and_then(|e| e.get("code")))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            body: data.to_string(),
            retry_after: None,
        }),
        _ => Ok(None),
    }
}

async fn send_responses_ws(
    http_url: &str,
    p: &CallParams<'_>,
    body: &Value,
    idle_timeout: Duration,
) -> Result<NormalizedResponse, ProviderError> {
    let ws_url = if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url.to_string()
    };
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| ProviderError::Network(error_chain(&e)))?;
    req.headers_mut().insert(
        HeaderName::from_static("user-agent"),
        HeaderValue::from_static(auth::USER_AGENT),
    );
    if let Some(tok) = p.token {
        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
            req.headers_mut().insert(HeaderName::from_static("authorization"), hv);
        }
    }
    if p.prompt_cache_key {
        let sid_str = Uuid::parse_str(p.session_id)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| p.session_id.to_string());
        if let Ok(hv) = HeaderValue::from_str(&sid_str) {
            req.headers_mut().insert(HeaderName::from_static("session_id"), hv);
        }
    }

    let (ws_stream, _) = tokio::time::timeout(Duration::from_secs(30), tokio_tungstenite::connect_async(req))
        .await
        .map_err(|_| ProviderError::Network("the WebSocket connection timed out".into()))?
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                let status = resp.status().as_u16();
                let retry_after = parse_retry_after(resp.headers());
                let body = resp
                    .into_body()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                ProviderError::HttpStatus { status, body, retry_after }
            }
            other => ProviderError::Network(error_chain(&other)),
        })?;
    let (mut write, mut read) = ws_stream.split();

    let mut create = body.clone();
    if let Some(obj) = create.as_object_mut() {
        obj.remove("stream");
        obj.remove("background");
        obj.insert("type".into(), json!("response.create"));
    }
    write
        .send(WsMessage::Text(create.to_string().into()))
        .await
        .map_err(|e| ProviderError::StreamInterrupted(error_chain(&e)))?;

    let mut current_id: Option<String> = None;
    let mut output_all: Vec<Value> = Vec::new();
    let mut items: Vec<(usize, Value)> = Vec::new();
    let mut consumed: Vec<String> = Vec::new();
    // Steered messages: sent and not yet answered, then accepted and waiting for the response that carries them.
    let mut pending: VecDeque<String> = VecDeque::new();
    let mut accepted: Vec<String> = Vec::new();
    let mut last: Option<NormalizedResponse> = None;
    let mut earlier_usage: Vec<Value> = Vec::new();
    let mut streaming = true;
    let mut last_frame = tokio::time::Instant::now();
    let mut last_ping = tokio::time::Instant::now();
    let mut clock = StallClock::new(idle_timeout);

    let failed = loop {
        if let (Some(rx), Some(resp_id)) = (&p.steer_rx, &current_id) {
            let drained: Vec<String> = rx.lock().unwrap().drain(..).collect();
            for msg in drained {
                let steer = json!({
                    "type": "response.steer",
                    "previous_response_id": resp_id,
                    "input": msg
                });
                // Not sent: the message still waits in the inbox for the next call.
                if write.send(WsMessage::Text(steer.to_string().into())).await.is_ok() {
                    pending.push_back(msg);
                }
            }
        }

        let maybe_frame = tokio::select! {
            res = read.next() => Some(res),
            _ = tokio::time::sleep(Duration::from_millis(50)) => None,
        };
        if clock.left().is_zero() || (maybe_frame.is_none() && last_frame.elapsed() >= idle_timeout) {
            break ProviderError::StreamStalled("WebSocket stream stalled".into());
        }
        let Some(next) = maybe_frame else {
            if last_ping.elapsed() >= Duration::from_secs(25) {
                last_ping = tokio::time::Instant::now();
                let _ = write.send(WsMessage::Ping(Vec::new().into())).await;
            }
            continue;
        };
        last_frame = tokio::time::Instant::now();
        let text = match next {
            None => break ProviderError::StreamInterrupted("WebSocket closed early".into()),
            Some(Err(e)) => break ProviderError::StreamInterrupted(error_chain(&e)),
            Some(Ok(WsMessage::Text(t))) => t,
            Some(Ok(WsMessage::Ping(d))) => {
                let _ = write.send(WsMessage::Pong(d)).await;
                continue;
            }
            Some(Ok(WsMessage::Close(_))) => {
                break ProviderError::StreamInterrupted("WebSocket closed by server".into())
            }
            Some(Ok(_)) => continue,
        };
        clock.saw(&text);
        let Ok(d) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let kind = d.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.steer.accepted" => accepted.extend(pending.pop_front()),
            "response.steer.failed" => {
                pending.pop_front();
            }
            "response.created" => {
                if current_id.is_some() {
                    // A continuation: it carries what was steered in.
                    for txt in accepted.drain(..) {
                        output_all.push(user_item(ProviderKind::Responses, &txt, &[]));
                        consumed.push(txt);
                    }
                }
                current_id = d
                    .get("response")
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                items.clear();
                streaming = true;
            }
            _ => {}
        }
        let mut ended = false;
        if let Some(resp) = handle_responses_event(&text, &mut items, p.on_stream.as_ref())? {
            output_all.extend(resp.output.as_array().into_iter().flatten().cloned());
            if let Some(prev) = last.replace(resp) {
                earlier_usage.push(prev.usage);
            }
            streaming = false;
            ended = true;
        }
        if !streaming && (ended || kind.starts_with("response.steer.")) {
            let calls = last
                .as_ref()
                .and_then(|r| r.output.as_array())
                .is_some_and(|a| a.iter().any(|it| it["type"] == "function_call"));
            if calls || (pending.is_empty() && accepted.is_empty()) {
                break ProviderError::StreamInterrupted(String::new()); // complete; what is left waits in the inbox
            }
            // Otherwise a steered message is still to be answered, or its continuation is still to come.
        }
    };
    // A finished reply counts even if the connection failed while a steered message was waiting.
    match last.filter(|_| !streaming) {
        Some(mut resp) => {
            resp.output = Value::Array(output_all);
            resp.steered_consumed = consumed;
            resp.earlier_usage = earlier_usage;
            resp.transport = "websocket";
            Ok(resp)
        }
        None => Err(failed),
    }
}

async fn send_chat(
    client: &reqwest::Client,
    p: &CallParams<'_>,
    idle_timeout: Duration,
) -> Result<NormalizedResponse, ProviderError> {
    if p.api_base.is_empty() {
        return Err(ProviderError::HttpStatus {
            status: 400,
            body: r#"{"error":{"message":"openai-chat needs api_base"}}"#.into(),
            retry_after: None,
        });
    }
    let url = format!("{}/chat/completions", p.api_base.trim_end_matches('/'));
    let mut body = build_chat_body(p, false);
    let mut req = client.post(&url).json(&body);
    if let Some(tok) = p.token {
        req = req.bearer_auth(tok);
        if p.api_base.to_ascii_lowercase().contains(".openai.azure.com") {
            req = req.header("api-key", tok);
        }
    }
    let mut resp = tokio::time::timeout(idle_timeout, req.send())
        .await
        .map_err(|_| ProviderError::StreamStalled("HTTP response headers timed out".into()))?
        .map_err(send_error)?;
    if resp.status().as_u16() == 400 {
        let err_body = resp.text().await.unwrap_or_default();
        if err_body.contains("stream_options") {
            body = build_chat_body(p, true);
            let mut retry_req = client.post(&url).json(&body);
            if let Some(tok) = p.token {
                retry_req = retry_req.bearer_auth(tok);
                if p.api_base.to_ascii_lowercase().contains(".openai.azure.com") {
                    retry_req = retry_req.header("api-key", tok);
                }
            }
            resp = tokio::time::timeout(idle_timeout, retry_req.send())
                .await
                .map_err(|_| ProviderError::StreamStalled("HTTP response headers timed out".into()))?
                .map_err(send_error)?;
        } else {
            return Err(ProviderError::HttpStatus {
                status: 400,
                body: err_body,
                retry_after: None,
            });
        }
    }
    let status = resp.status();
    let retry_after = parse_retry_after(resp.headers());
    if !status.is_success() {
        let err_body = resp.text().await.unwrap_or_default();
        return Err(ProviderError::HttpStatus {
            status: status.as_u16(),
            body: err_body,
            retry_after,
        });
    }
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if ctype.contains("event-stream") || (body["stream"] == Value::Bool(true) && !ctype.contains("json")) {
        let mut sse = SseBuffer::default();
        let mut stream = resp.bytes_stream();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut model: Option<String> = None;
        let mut usage = json!({});
        let mut finish_reason: Option<String> = None;
        let mut calls: BTreeMap<usize, Value> = BTreeMap::new();
        let mut started_reasoning = false;
        let mut seen_done = false;

        let mut clock = StallClock::new(idle_timeout);
        loop {
            let chunk = clock.next(&mut stream, "the chat stream").await?;
            let ended = chunk.is_none();
            let events = match chunk {
                Some(bytes) => sse.feed(&bytes),
                None => sse.finish().into_iter().collect(), // the last event may lack its blank line
            };
            for (_, data) in events {
                clock.saw(&data);
                if data.trim() == "[DONE]" {
                    seen_done = true;
                    break;
                }
                let Ok(chunk_val) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if let Some(err) = chunk_val.get("error").filter(|v| !v.is_null()) {
                    return Err(ProviderError::StreamFailure {
                        code: err.get("code").and_then(Value::as_str).map(ToOwned::to_owned),
                        body: chunk_val.to_string(),
                        retry_after,
                    });
                }
                if let Some(m) = chunk_val.get("model").and_then(Value::as_str) {
                    model = Some(m.to_string());
                }
                if let Some(u) = chunk_val.get("usage").filter(|v| !v.is_null()) {
                    usage = u.clone();
                }
                for choice in chunk_val.get("choices").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                        finish_reason = Some(fr.to_string());
                    }
                    let delta = &choice["delta"];
                    if let Some(r) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                    {
                        if !started_reasoning {
                            started_reasoning = true;
                            if let Some(cb) = &p.on_stream {
                                cb(StreamSignal::ReasoningStart);
                            }
                        }
                        reasoning.push_str(r);
                        if let Some(cb) = &p.on_stream {
                            cb(StreamSignal::ReasoningDelta(r.to_string()));
                        }
                    }
                    if let Some(txt) = delta.get("content").and_then(Value::as_str) {
                        content.push_str(txt);
                        if let Some(cb) = &p.on_stream {
                            cb(StreamSignal::TextDelta(txt.to_string()));
                        }
                    }
                    for tc in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                        let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let entry = calls.entry(idx).or_insert_with(|| {
                            json!({ "id": "", "type": "function", "function": { "name": "", "arguments": "" } })
                        });
                        if let Some(id) = tc.get("id").and_then(Value::as_str) {
                            entry["id"] = json!(id);
                        }
                        if let Some(fn_obj) = tc.get("function") {
                            if let Some(name) = fn_obj.get("name").and_then(Value::as_str) {
                                let cur = entry["function"]["name"].as_str().unwrap_or("").to_string();
                                entry["function"]["name"] = json!(cur + name);
                            }
                            if let Some(args) = fn_obj.get("arguments").and_then(Value::as_str) {
                                let cur = entry["function"]["arguments"].as_str().unwrap_or("").to_string();
                                entry["function"]["arguments"] = json!(cur + args);
                            }
                        }
                    }
                }
            }
            if seen_done || ended {
                break;
            }
        }
        if !seen_done && finish_reason.is_none() {
            return Err(ProviderError::StreamInterrupted(
                "the chat stream ended before the reply was finished".into(),
            ));
        }

        let mut out = json!({ "role": "assistant", "content": content });
        if !calls.is_empty() {
            out["tool_calls"] = Value::Array(calls.into_values().collect());
        }
        if !reasoning.is_empty() {
            out["reasoning_content"] = json!(reasoning);
        }
        if let Some(cb) = &p.on_stream {
            cb(StreamSignal::Completed);
        }
        return Ok(NormalizedResponse {
            output: out,
            usage: normalize_chat_usage(&usage),
            status: if finish_reason.as_deref() == Some("length") {
                "incomplete"
            } else {
                "completed"
            }
            .into(),
            model,
            incomplete_details: (finish_reason.as_deref() == Some("length")).then(|| json!({"reason": "max_output_tokens"})),
            refusal: (finish_reason.as_deref() == Some("content_filter")).then(|| json!({"type": "refusal", "category": "content_filter"})),
            stop_reason: finish_reason,
            steered_consumed: Vec::new(),
            earlier_usage: Vec::new(),
            transport: "http",
        });
    }

    let val: Value = resp
        .json()
        .await
        .map_err(|e| ProviderError::StreamInterrupted(error_chain(&e)))?;
    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        return Err(ProviderError::StreamFailure {
            code: err.get("code").and_then(Value::as_str).map(ToOwned::to_owned),
            body: val.to_string(),
            retry_after,
        });
    }
    let choice = &val["choices"][0];
    let msg = choice.get("message").cloned().unwrap_or_else(|| json!({ "role": "assistant", "content": "" }));
    let finish = choice.get("finish_reason").and_then(Value::as_str).map(ToOwned::to_owned);
    Ok(NormalizedResponse {
        output: msg,
        usage: normalize_chat_usage(&val["usage"]),
        status: if finish.as_deref() == Some("length") { "incomplete" } else { "completed" }.into(),
        model: val.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
        incomplete_details: (finish.as_deref() == Some("length")).then(|| json!({"reason": "max_output_tokens"})),
        refusal: (finish.as_deref() == Some("content_filter")).then(|| json!({"type": "refusal", "category": "content_filter"})),
        stop_reason: finish,
        steered_consumed: Vec::new(),
            earlier_usage: Vec::new(),
        transport: "http",
    })
}

fn normalize_chat_usage(u: &Value) -> Value {
    let details = &u["prompt_tokens_details"];
    let cached = details
        .get("cached_tokens")
        .or_else(|| u.get("prompt_cache_hit_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let write = details
        .get("cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut out = json!({
        "input_tokens": u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
        "input_tokens_details": { "cached_tokens": cached, "cache_write_tokens": write },
        "output_tokens": u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
    });
    if let Some(c) = u.get("cost").and_then(Value::as_f64) {
        out["cost_usd"] = json!(c);
    }
    out
}

fn anthropic_endpoint(
    api_base: &str,
    model: &str,
    accounts: Option<&Value>,
    auth_mode: &str,
    stream: bool,
    body: &mut Value,
) -> Result<(String, bool), ProviderError> {
    let base = api_base.trim_end_matches('/');
    if auth_mode == "google" {
        let vertex_re = Regex::new(r"^(https?://[^/]+/v1)/projects/([^/]+)/locations/([^/]+)/?$").unwrap();
        let Some(caps) = vertex_re.captures(base) else {
            return Err(ProviderError::HttpStatus {
                status: 400,
                body: format!(
                    r#"{{"error":{{"message":"{api_base} is not a Vertex AI address like https://aiplatform.googleapis.com/v1/projects/<project>/locations/global"}}}}"#
                ),
                retry_after: None,
            });
        };
        let model_name = deployment(model, accounts);
        let verb = if stream { "streamRawPredict" } else { "rawPredict" };
        if let Some(obj) = body.as_object_mut() {
            obj.remove("model");
            obj.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
        }
        return Ok((
            format!("{}/projects/{}/locations/{}/publishers/anthropic/models/{model_name}:{verb}", &caps[1], &caps[2], &caps[3]),
            true,
        ));
    }
    let url = if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    };
    Ok((url, false))
}

fn anthropic_request(
    client: &reqwest::Client,
    url: &str,
    api_base: &str,
    tok: &str,
    is_vertex: bool,
) -> reqwest::RequestBuilder {
    let req = client
        .post(url)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "prompt-caching-2024-07-31");
    let low_base = api_base.to_ascii_lowercase();
    if is_vertex || low_base.contains("amazonaws.com") {
        req.bearer_auth(tok)
    } else if low_base.contains(".services.ai.azure.com") {
        req.header("x-api-key", tok).header("api-key", tok)
    } else {
        req.header("x-api-key", tok)
    }
}

/// Sends `wire`, an Anthropic request that was already answered, again with no output, so that its prompt cache does
/// not expire. Returns the usage, or the HTTP status of a refusal (0 when there was no answer).
pub async fn refresh_cache(
    wire: &Value,
    api_base: &str,
    model: &str,
    accounts: Option<&Value>,
    auth_mode: &str,
    tok: &str,
) -> Result<Value, u16> {
    let mut body = wire.clone();
    body["max_tokens"] = json!(0);
    body["stream"] = json!(false);
    let (url, is_vertex) =
        anthropic_endpoint(api_base, model, accounts, auth_mode, false, &mut body).map_err(|_| 400u16)?;
    let client = auth::shared_http_client().map_err(|_| 0u16)?;
    let req = anthropic_request(&client, &url, api_base, tok, is_vertex).json(&body);
    let resp = req.timeout(Duration::from_secs(30)).send().await.map_err(|_| 0u16)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(status.as_u16());
    }
    let val: Value = resp.json().await.map_err(|_| 0u16)?;
    let n = |k: &str| val["usage"][k].as_u64().unwrap_or(0);
    let (read, write) = (n("cache_read_input_tokens"), n("cache_creation_input_tokens"));
    Ok(json!({
        "input_tokens": n("input_tokens") + read + write,
        "input_tokens_details": { "cached_tokens": read, "cache_write_tokens": write },
        "output_tokens": n("output_tokens")
    }))
}

async fn send_anthropic(
    client: &reqwest::Client,
    p: &CallParams<'_>,
    idle_timeout: Duration,
) -> Result<NormalizedResponse, ProviderError> {
    let Some(tok) = p.token.filter(|s| !s.is_empty()) else {
        return Err(ProviderError::HttpStatus {
            status: 401,
            body: r#"{"error":{"type":"authentication_error","message":"missing Anthropic API key"}}"#.into(),
            retry_after: None,
        });
    };
    let mut body = build_anthropic_body(p);
    let (url, is_vertex) =
        anthropic_endpoint(p.api_base, p.model, p.accounts, p.auth_mode, p.stream, &mut body)?;
    let req = anthropic_request(client, &url, p.api_base, tok, is_vertex);
    let resp = tokio::time::timeout(idle_timeout, req.json(&body).send())
        .await
        .map_err(|_| ProviderError::StreamStalled("HTTP response headers timed out".into()))?
        .map_err(send_error)?;
    let status = resp.status();
    let retry_after = parse_retry_after(resp.headers());
    if !status.is_success() {
        let err_body = resp.text().await.unwrap_or_default();
        return Err(ProviderError::HttpStatus {
            status: status.as_u16(),
            body: err_body,
            retry_after,
        });
    }

    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if ctype.contains("event-stream") || body["stream"] == Value::Bool(true) {
        let mut sse = SseBuffer::default();
        let mut stream = resp.bytes_stream();
        let mut blocks: Vec<Value> = Vec::new();
        let mut partial_args: HashMap<usize, String> = HashMap::new();
        let mut stop_reason: Option<String> = None;
        let mut model: Option<String> = None;
        let mut input_tokens = 0u64;
        let mut cache_read = 0u64;
        let mut cache_write = 0u64;
        let mut output_tokens = 0u64;

        let mut clock = StallClock::new(idle_timeout);
        while let Some(chunk) = clock.next(&mut stream, "the Anthropic stream").await? {
            for (ev, data) in sse.feed(&chunk) {
                clock.saw(&data);
                let Ok(d) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                let kind = d.get("type").and_then(Value::as_str).or(ev.as_deref()).unwrap_or("");
                match kind {
                    "error" => {
                        return Err(ProviderError::StreamFailure {
                            code: d.get("error").and_then(|e| e.get("type")).and_then(Value::as_str).map(ToOwned::to_owned),
                            body: data,
                            retry_after,
                        })
                    }
                    "message_start" => {
                        let msg = &d["message"];
                        model = msg.get("model").and_then(Value::as_str).map(ToOwned::to_owned);
                        let u = &msg["usage"];
                        input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                        cache_read = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                        cache_write = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    }
                    "content_block_start" => {
                        let idx = d.get("index").and_then(Value::as_u64).unwrap_or(blocks.len() as u64) as usize;
                        while blocks.len() <= idx {
                            blocks.push(json!({}));
                        }
                        blocks[idx] = d.get("content_block").cloned().unwrap_or_else(|| json!({}));
                        if blocks[idx].get("type").and_then(Value::as_str) == Some("thinking") {
                            if let Some(cb) = &p.on_stream {
                                cb(StreamSignal::ReasoningStart);
                            }
                        }
                    }
                    "content_block_delta" => {
                        let idx = d.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let delta = &d["delta"];
                        let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
                        if let Some(block) = blocks.get_mut(idx) {
                            match dtype {
                                "text_delta" => {
                                    let t = delta.get("text").and_then(Value::as_str).unwrap_or("");
                                    let prev = block.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                                    block["text"] = json!(prev + t);
                                    if let Some(cb) = &p.on_stream {
                                        cb(StreamSignal::TextDelta(t.to_string()));
                                    }
                                }
                                "thinking_delta" => {
                                    let t = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                                    let prev = block.get("thinking").and_then(Value::as_str).unwrap_or("").to_string();
                                    block["thinking"] = json!(prev + t);
                                    if let Some(cb) = &p.on_stream {
                                        cb(StreamSignal::ReasoningDelta(t.to_string()));
                                    }
                                }
                                "signature_delta" => {
                                    let s = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                                    let prev = block.get("signature").and_then(Value::as_str).unwrap_or("").to_string();
                                    block["signature"] = json!(prev + s);
                                }
                                "input_json_delta" => {
                                    let pj = delta.get("partial_json").and_then(Value::as_str).unwrap_or("");
                                    partial_args.entry(idx).or_default().push_str(pj);
                                }
                                _ => {}
                            }
                        }
                    }
                    "content_block_stop" => {
                        let idx = d.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(raw_json) = partial_args.remove(&idx) {
                            if let Some(block) = blocks.get_mut(idx) {
                                block["input"] = serde_json::from_str(&raw_json).unwrap_or_else(|_| json!({}));
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(sr) = d.get("delta").and_then(|dl| dl.get("stop_reason")).and_then(Value::as_str) {
                            stop_reason = Some(sr.to_string());
                        }
                        if let Some(ot) = d.get("usage").and_then(|u| u.get("output_tokens")).and_then(Value::as_u64) {
                            output_tokens = ot;
                        }
                    }
                    "message_stop" => {
                        if let Some(cb) = &p.on_stream {
                            cb(StreamSignal::Completed);
                        }
                        return Ok(NormalizedResponse {
                            output: Value::Array(blocks),
                            usage: json!({
                                "input_tokens": input_tokens + cache_read + cache_write,
                                "input_tokens_details": {
                                    "cached_tokens": cache_read,
                                    "cache_write_tokens": cache_write
                                },
                                "output_tokens": output_tokens
                            }),
                            status: if stop_reason.as_deref() == Some("max_tokens") {
                                "incomplete"
                            } else {
                                "completed"
                            }
                            .into(),
                            model,
                            incomplete_details: (stop_reason.as_deref() == Some("max_tokens")).then(|| json!({"reason": "max_output_tokens"})),
                            refusal: (stop_reason.as_deref() == Some("refusal")).then(|| json!({"type": "refusal"})),
                            stop_reason,
                            steered_consumed: Vec::new(),
            earlier_usage: Vec::new(),
                            transport: "http",
                        });
                    }
                    _ => {}
                }
            }
        }
        return Err(ProviderError::StreamInterrupted(
            "Anthropic stream ended before message_stop".into(),
        ));
    }

    let val: Value = resp
        .json()
        .await
        .map_err(|e| ProviderError::StreamInterrupted(error_chain(&e)))?;
    let u = &val["usage"];
    let inp = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cr = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cw = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let sr = val.get("stop_reason").and_then(Value::as_str).map(ToOwned::to_owned);
    Ok(NormalizedResponse {
        output: val.get("content").cloned().unwrap_or_else(|| json!([])),
        usage: json!({
            "input_tokens": inp + cr + cw,
            "input_tokens_details": { "cached_tokens": cr, "cache_write_tokens": cw },
            "output_tokens": u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0)
        }),
        status: if sr.as_deref() == Some("max_tokens") {
            "incomplete"
        } else {
            "completed"
        }
        .into(),
        model: val.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
        incomplete_details: (sr.as_deref() == Some("max_tokens")).then(|| json!({"reason": "max_output_tokens"})),
        refusal: (sr.as_deref() == Some("refusal")).then(|| json!({"type": "refusal"})),
        stop_reason: sr,
        steered_consumed: Vec::new(),
            earlier_usage: Vec::new(),
        transport: "http",
    })
}

fn parse_retry_after(headers: &HeaderMap) -> Option<f64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    let secs = raw.parse::<f64>().ok().or_else(|| {
        let at = chrono::DateTime::parse_from_rfc2822(raw).ok()?;
        Some(at.timestamp() as f64 - auth::now_epoch())
    })?;
    secs.is_finite().then(|| secs.max(0.0))
}

/// `retry_after_ms` in an error sent inside a stream, in seconds.
pub fn body_retry_after(body: &str) -> Option<f64> {
    let v: Value = serde_json::from_str(body).ok()?;
    let err = v.get("error").filter(|e| e.is_object()).unwrap_or(&v);
    let ms = err.get("retry_after_ms")?;
    let ms = ms.as_f64().or_else(|| ms.as_str()?.parse().ok())?;
    Some((ms / 1000.0).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_keeps_characters_and_events_split_across_chunks() {
        let text = "data: {\"t\":\"é✓\"}\r\n\r\ndata: b\n\n: ping\n\n";
        for size in 1..6 {
            let mut sse = SseBuffer::default();
            let got: Vec<String> =
                text.as_bytes().chunks(size).flat_map(|c| sse.feed(c)).map(|(_, data)| data).collect();
            assert_eq!(got, ["{\"t\":\"é✓\"}", "b"], "chunks of {size}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alives_do_not_hold_a_dead_stream_open() {
        let mut clock = StallClock::new(Duration::from_secs(10));
        let pings = futures_util::stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Some((Ok::<_, reqwest::Error>(()), ()))
        });
        let mut pings = Box::pin(pings);
        let t0 = tokio::time::Instant::now();
        while clock.next(&mut pings, "the stream").await.is_ok() {
            clock.saw(r#"{"type": "ping"}"#);
        }
        assert_eq!(t0.elapsed().as_secs(), 40);
    }

    #[test]
    fn chat_parts_from_other_apis_are_repaired() {
        let mut part = json!({ "type": "input_image", "image_url": "data:image/png;base64,AA" });
        repair_chat_part(&mut part);
        assert_eq!(part, json!({ "type": "image_url", "image_url": { "url": "data:image/png;base64,AA" } }));
        let mut nested = json!({ "type": "image_url", "image_url": { "type": "image_url", "image_url": { "url": "u" } } });
        repair_chat_part(&mut nested);
        assert_eq!(nested["image_url"]["url"], "u");
        let mut broken = json!({ "type": "image", "source": {} });
        repair_chat_part(&mut broken);
        assert_eq!(broken["type"], "text");
    }

    #[test]
    fn retry_after_reads_dates_and_stream_errors() {
        let mut h = HeaderMap::new();
        let at = chrono::Utc::now() + chrono::Duration::seconds(30);
        h.insert("retry-after", at.to_rfc2822().parse().unwrap());
        let s = parse_retry_after(&h).unwrap();
        assert!((25.0..=31.0).contains(&s), "{s}");
        assert_eq!(body_retry_after(r#"{"error":{"retry_after_ms":1500}}"#), Some(1.5));
    }

    #[test]
    fn image_mime_sniffs_real_magic_headers() {
        assert_eq!(image_mime(b"\x89PNG\r\n\x1a\nxxxx"), Some("image/png"));
        assert_eq!(image_mime(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(image_mime(b"<html>error</html>"), None);
    }

    #[test]
    fn pair_calls_closes_orphaned_tool_calls_across_all_providers() {
        let mut resp_items = vec![json!({ "type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{}" })];
        assert_eq!(pair_calls(ProviderKind::Responses, &mut resp_items, "err"), 1);
        assert_eq!(resp_items.len(), 2);

        let mut chat_items = vec![json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "t1", "type": "function", "function": { "name": "bash", "arguments": "{}" } }] })];
        assert_eq!(pair_calls(ProviderKind::Chat, &mut chat_items, "err"), 1);
        assert_eq!(chat_items[1]["role"], "tool");
    }

    #[test]
    fn roundtrip_conversion_responses_to_chat_and_back() {
        let orig = vec![
            user_item(ProviderKind::Responses, "hello", &[]),
            json!({ "type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"ls\"}" }),
            tool_result_item(ProviderKind::Responses, "c1", "ok"),
        ];
        let chat = convert_transcript(&orig, ProviderKind::Responses, ProviderKind::Chat);
        assert_eq!(chat.len(), 3);
        let back = convert_transcript(&chat, ProviderKind::Chat, ProviderKind::Responses);
        assert_eq!(back[1]["type"], "function_call");
        assert_eq!(back[2]["type"], "function_call_output");
    }

    #[test]
    fn provider_effort_and_vertex_endpoint_match_upstream_rules() {
        let mut glm = json!({});
        apply_chat_effort(&mut glm, "none", "api.z.ai", "glm-5.3");
        assert_eq!(glm["thinking"]["type"], "enabled");
        assert!(glm.get("reasoning_effort").is_none());

        let mut kimi = json!({});
        apply_chat_effort(&mut kimi, "high", "api.moonshot.ai", "kimi-k3.1-pro");
        assert_eq!(kimi["reasoning_effort"], "high");

        let mut qwen = json!({});
        apply_chat_effort(&mut qwen, "medium", "dashscope-intl.aliyuncs.com", "qwen3.8-max");
        assert_eq!(qwen["enable_thinking"], true);
        assert_eq!(qwen["reasoning_effort"], "medium");

        let mut minimax = json!({});
        apply_chat_effort(&mut minimax, "none", "api.minimax.io", "minimax-m3.1-flash");
        assert!(minimax.get("thinking").is_none());

        let mut ant_body = json!({ "model": "claude-opus-5-5", "max_tokens": 100 });
        let (v_url, is_v) = anthropic_endpoint(
            "https://aiplatform.googleapis.com/v1/projects/demo-proj/locations/global",
            "claude-opus-5-5",
            None,
            "google",
            true,
            &mut ant_body,
        )
        .unwrap();
        assert!(is_v);
        assert_eq!(
            v_url,
            "https://aiplatform.googleapis.com/v1/projects/demo-proj/locations/global/publishers/anthropic/models/claude-opus-5-5:streamRawPredict"
        );
        assert_eq!(ant_body["anthropic_version"], "vertex-2023-10-16");
        assert!(ant_body.get("model").is_none());
    }

    #[test]
    fn should_use_ws_skips_when_proxy_or_ca_present() {
        let cancel = AtomicBool::new(false);
        let base_params = CallParams {
            kind: ProviderKind::Responses,
            model: "gpt-6-astra",
            api_base: "https://api.openai.com/v1",
            token: Some("sk-test"),
            auth_mode: "bearer",
            is_chatgpt_plan: false,
            session_id: "s1",
            prompt: "",
            items: &[],
            tools: &[],
            stream: true,
            prompt_cache_key: true,
            reasoning_effort: "high",
            reasoning_summary: None,
            service_tier: None,
            max_output_tokens: None,
            parallel_tool_calls: true,
            accounts: None,
            send_reasoning: None,
            request_extra: None,
            stream_idle_timeout_ms: 300_000,
            steerable: true,
            ws_disabled: false,
            on_stream: None,
            cancel: Arc::new(cancel),
            steer_rx: None,
        };
        assert!(should_use_ws_with_proxy(&base_params, false));
        assert!(!should_use_ws_with_proxy(&base_params, true));
    }

    #[test]
    fn ws_fallback_never_masks_stream_failure_or_client_api_errors() {
        let quota_err = ProviderError::StreamFailure {
            code: Some("subscription_sharing_usage_limit_exceeded".into()),
            body: r#"{"error":{"message":"Usage limit reached"}}"#.into(),
            retry_after: None,
        };
        assert!(!is_ws_transport_fallback_err(&quota_err));
        assert!(!quota_err.to_string().contains("Some("));
        assert!(quota_err.to_string().contains("Usage limit reached"));

        assert!(!is_ws_transport_fallback_err(&ProviderError::HttpStatus {
            status: 401,
            body: "unauthorized".into(),
            retry_after: None,
        }));
        assert!(!is_ws_transport_fallback_err(&ProviderError::HttpStatus {
            status: 429,
            body: "rate limit".into(),
            retry_after: None,
        }));
        assert!(is_ws_transport_fallback_err(&ProviderError::StreamInterrupted(
            "Connection reset without closing handshake".into()
        )));
    }
}
