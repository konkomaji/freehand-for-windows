//! Agent Client Protocol (ACP) v1 JSON-RPC server over stdio (`freehand acp`).

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};

use freehand_core::agent::{Agent, AgentEvent};
use freehand_core::providers::StreamSignal;
use freehand_session::{export, session};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_SESSIONS: usize = 64;

struct AcpSession {
    agent: Arc<tokio::sync::Mutex<Agent>>,
}

/// Runs ACP v1 JSON-RPC loop synchronously reading stdin lines and emitting JSON-RPC replies/notifications to stdout.
pub async fn run_stdio() -> io::Result<()> {
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let sessions: Arc<tokio::sync::Mutex<HashMap<String, AcpSession>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));

    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            if !line.trim().is_empty() && line_tx.send(line).is_err() {
                break;
            }
        }
    });

    while let Some(raw) = line_rx.recv().await {
        let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        let reply: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "agentInfo": { "name": "freehand", "title": "Freehand", "version": env!("CARGO_PKG_VERSION") },
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": { "image": true, "embeddedContext": true, "audio": false }
                }
            })),
            "session/new" => {
                let guard = sessions.lock().await;
                if guard.len() >= MAX_SESSIONS {
                    Err((-32000, "too many concurrent ACP sessions".into()))
                } else {
                    drop(guard);
                    let cwd = params
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(PathBuf::from);
                    match session::create(cwd.as_deref(), false, None, None) {
                        Ok(dir) => match Agent::open(&dir) {
                            Ok(mut ag) => {
                                if let Some(srvs) = params.get("mcpServers").and_then(Value::as_array).filter(|a| !a.is_empty()) {
                                    let names: Vec<(String, String)> = srvs
                                        .iter()
                                        .filter_map(|s| {
                                            let n = s.get("name").and_then(Value::as_str)?.to_string();
                                            let t = s.get("command").or_else(|| s.get("url")).and_then(Value::as_str).unwrap_or("mcp").to_string();
                                            Some((n, t))
                                        })
                                        .collect();
                                    if !names.is_empty() {
                                        let dir_path = cwd.unwrap_or_else(|| PathBuf::from(&ag.cfg.workdir));
                                        let ctx = session::context_block_with_mcp(&dir_path, ag.cfg.project_instructions == Some(true), &names);
                                        ag.notes.push(ctx);
                                    }
                                }
                                let sid = dir.file_name().unwrap().to_string_lossy().into_owned();
                                sessions.lock().await.insert(
                                    sid.clone(),
                                    AcpSession {
                                        agent: Arc::new(tokio::sync::Mutex::new(ag)),
                                    },
                                );
                                Ok(json!({ "sessionId": sid }))
                            }
                            Err(e) => Err((-32603, e.to_string())),
                        },
                        Err(e) => Err((-32603, e.to_string())),
                    }
                }
            }
            "session/load" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match session::resolve_session(&sid) {
                    Some(dir) => match Agent::open(&dir) {
                        Ok(ag) => {
                            for entry in export::timeline(&dir) {
                                for n in timeline_to_acp_updates(&sid, &entry) {
                                    emit_json(&stdout, &json!({ "jsonrpc": "2.0", "method": "session/update", "params": n }));
                                }
                            }
                            sessions.lock().await.insert(
                                sid.clone(),
                                AcpSession {
                                    agent: Arc::new(tokio::sync::Mutex::new(ag)),
                                },
                            );
                            Ok(json!({ "sessionId": sid }))
                        }
                        Err(e) => Err((-32603, e.to_string())),
                    },
                    None => Err((-32602, format!("unknown session {sid:?}"))),
                }
            }
            "session/cancel" => {
                let sid = params.get("sessionId").and_then(Value::as_str).unwrap_or("");
                if let Some(sess) = sessions.lock().await.get(sid) {
                    let ag = sess.agent.lock().await;
                    ag.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(json!({}))
            }
            "session/prompt" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let (text, images) = extract_prompt_parts(&params);
                let agent_opt = sessions.lock().await.get(&sid).map(|s| s.agent.clone());
                if let (Some(ag_arc), Some(req_id)) = (agent_opt, id.clone()) {
                    let out_clone = stdout.clone();
                    tokio::spawn(async move {
                        let mut ag = ag_arc.lock().await;
                        let mut rx = ag.observer.subscribe();
                        let sid_ev = sid.clone();
                        let out_ev = out_clone.clone();
                        let fwd = tokio::spawn(async move {
                            while let Ok(ev) = rx.recv().await {
                                if let Some(update) = to_acp_update(&sid_ev, &ev) {
                                    emit_json(&out_ev, &json!({ "jsonrpc": "2.0", "method": "session/update", "params": update }));
                                }
                            }
                        });
                        let img_refs: Vec<(&str, &[u8])> = images
                            .iter()
                            .map(|(n, b)| (n.as_str(), b.as_slice()))
                            .collect();
                        let res = ag.run_turn(&text, &img_refs).await;
                        let cancelled = ag.cancel.load(std::sync::atomic::Ordering::SeqCst);
                        fwd.abort();
                        let payload = match res {
                            Ok(_) if cancelled => json!({ "jsonrpc": "2.0", "id": req_id, "result": { "stopReason": "cancelled" } }),
                            Ok(_) => json!({ "jsonrpc": "2.0", "id": req_id, "result": { "stopReason": "end_turn" } }),
                            Err(_) if cancelled => json!({ "jsonrpc": "2.0", "id": req_id, "result": { "stopReason": "cancelled" } }),
                            Err(e) => json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": -32000, "message": e } }),
                        };
                        emit_json(&out_clone, &payload);
                    });
                    continue;
                }
                Err((-32602, format!("unknown session {sid:?}")))
            }
            _ => Err((-32601, format!("method not found: {method}"))),
        };

        if let Some(req_id) = id {
            let payload = match reply {
                Ok(res) => json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
                Err((code, message)) => json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": code, "message": message } }),
            };
            emit_json(&stdout, &payload);
        }
    }
    Ok(())
}

fn emit_json(stdout: &Arc<Mutex<io::Stdout>>, val: &Value) {
    let mut guard = stdout.lock().unwrap();
    let _ = writeln!(guard, "{val}");
    let _ = guard.flush();
}

fn extract_prompt_parts(params: &Value) -> (String, Vec<(String, Vec<u8>)>) {
    if let Some(s) = params.get("prompt").and_then(Value::as_str) {
        return (s.to_string(), Vec::new());
    }
    let mut texts = Vec::new();
    let mut images = Vec::new();
    if let Some(arr) = params.get("prompt").and_then(Value::as_array) {
        for (i, p) in arr.iter().enumerate() {
            let ptype = p.get("type").and_then(Value::as_str).unwrap_or("text");
            match ptype {
                "image" => {
                    if let Some(b64) = p.get("data").and_then(Value::as_str) {
                        let raw_b64 = b64.split(',').next_back().unwrap_or(b64);
                        if let Ok(bytes) = B64.decode(raw_b64) {
                            let mime = p.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                            let ext = mime.rsplit('/').next().unwrap_or("png");
                            images.push((format!("acp_{i}.{ext}"), bytes));
                        }
                    }
                }
                "resource" => {
                    if let Some(res) = p.get("resource") {
                        let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                        if let Some(txt) = res.get("text").and_then(Value::as_str) {
                            texts.push(if uri.is_empty() { txt.to_string() } else { format!("[{uri}]\n{txt}") });
                        }
                    }
                }
                "resource_link" => {
                    if let Some(uri) = p.get("uri").and_then(Value::as_str) {
                        texts.push(uri.to_string());
                    }
                }
                _ => {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        texts.push(t.to_string());
                    }
                }
            }
        }
    }
    (texts.join("\n"), images)
}

fn timeline_to_acp_updates(sid: &str, entry: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "user" => {
            if let Some(t) = entry.get("text").and_then(Value::as_str) {
                out.push(json!({
                    "sessionId": sid,
                    "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": t } }
                }));
            }
        }
        "assistant" => {
            if let Some(t) = entry.get("text").and_then(Value::as_str) {
                out.push(json!({
                    "sessionId": sid,
                    "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": t } }
                }));
            }
        }
        "bash" => {
            let cid = entry.get("call_id").and_then(Value::as_str).unwrap_or("call");
            let title = entry
                .get("args")
                .and_then(|a| a.get("description").or_else(|| a.get("command")))
                .and_then(Value::as_str)
                .unwrap_or("bash");
            out.push(json!({
                "sessionId": sid,
                "update": { "sessionUpdate": "tool_call", "toolCallId": cid, "title": title, "kind": "execute", "status": "completed" }
            }));
        }
        _ => {}
    }
    out
}

fn to_acp_update(sid: &str, ev: &AgentEvent) -> Option<Value> {
    match ev {
        AgentEvent::Stream(StreamSignal::TextDelta(t)) => Some(json!({
            "sessionId": sid,
            "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": t } }
        })),
        AgentEvent::ToolStart { call_id, name, args, .. } => Some(json!({
            "sessionId": sid,
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": call_id,
                "title": args.get("description").and_then(Value::as_str).unwrap_or(name),
                "kind": "execute",
                "status": "in_progress"
            }
        })),
        AgentEvent::ToolEnd { call_id, result, .. } => Some(json!({
            "sessionId": sid,
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "status": "completed",
                "content": [{ "type": "content", "content": { "type": "text", "text": result } }]
            }
        })),
        _ => None,
    }
}
