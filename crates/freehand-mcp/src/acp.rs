//! Agent Client Protocol (ACP) v1 JSON-RPC server over stdio (`freehand acp`).

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Map, Value};

use freehand_core::agent::{Agent, AgentEvent};
use freehand_core::providers::StreamSignal;
use freehand_core::win;
use freehand_session::{export, hooks, session};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_SESSIONS: usize = 64;

struct AcpSession {
    agent: Arc<tokio::sync::Mutex<Agent>>,
    /// Kept outside the lock, which a running turn holds.
    cancel: Arc<AtomicBool>,
    /// The MCP servers the client asked for.
    mcp: Vec<String>,
}

impl AcpSession {
    fn open(dir: &Path, params: &Value) -> Result<Self, String> {
        let mut agent = Agent::open(dir).map_err(|e| e.to_string())?;
        let mcp = save_client_servers(dir, params).map_err(|e| e.to_string())?;
        let cwd = PathBuf::from(&agent.cfg.workdir);
        hooks::attach(&mut agent, &session::load_settings(), &cwd);
        let cancel = agent.cancel.clone();
        Ok(Self { agent: Arc::new(tokio::sync::Mutex::new(agent)), cancel, mcp })
    }
}

/// Writes the client's MCP servers to the session folder, where `freehand mcp` finds them when the model runs it from
/// bash in this session. Returns their names.
fn save_client_servers(dir: &Path, params: &Value) -> io::Result<Vec<String>> {
    let pairs = |v: &Value| -> Value {
        let one = |p: &Value| Some((p["name"].as_str()?.to_string(), p["value"].clone()));
        Value::Object(v.as_array().into_iter().flatten().filter_map(one).collect())
    };
    let mut servers = Map::new();
    for s in params["mcpServers"].as_array().into_iter().flatten() {
        let Some(name) = s["name"].as_str() else { continue };
        let spec = if s["url"].is_string() {
            json!({ "url": s["url"], "headers": pairs(&s["headers"]) })
        } else {
            json!({ "command": s["command"], "args": s["args"].as_array().cloned().unwrap_or_default(), "env": pairs(&s["env"]) })
        };
        servers.insert(name.to_string(), spec);
    }
    let names = servers.keys().cloned().collect();
    if !servers.is_empty() {
        win::atomic_write_json(&dir.join("mcp.json"), &json!({ "mcpServers": servers }))?;
    }
    Ok(names)
}

/// What the model gets before the first message of a session: the same context every other way to start one gives.
fn first_message_context(agent: &Agent, client_servers: &[String]) -> String {
    let cwd = PathBuf::from(&agent.cfg.workdir);
    let trusted = agent.cfg.project_instructions == Some(true);
    let mut names: Vec<String> = session::mcp_servers(&cwd, trusted).into_keys().collect();
    names.extend(client_servers.iter().filter(|n| !names.contains(n)).cloned().collect::<Vec<_>>());
    session::context_block_with_mcp(&cwd, trusted, &names)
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
                    let opened = session::create(cwd.as_deref(), false, None, None)
                        .map_err(|e| e.to_string())
                        .and_then(|dir| Ok((AcpSession::open(&dir, &params)?, dir)));
                    match opened {
                        Ok((sess, dir)) => {
                            let sid = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            sessions.lock().await.insert(sid.clone(), sess);
                            Ok(json!({ "sessionId": sid }))
                        }
                        Err(e) => Err((-32603, e)),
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
                    Some(dir) => match AcpSession::open(&dir, &params) {
                        Ok(sess) => {
                            for entry in export::timeline(&dir) {
                                for n in timeline_to_acp_updates(&sid, &entry) {
                                    emit_json(&stdout, &json!({ "jsonrpc": "2.0", "method": "session/update", "params": n }));
                                }
                            }
                            sessions.lock().await.insert(sid.clone(), sess);
                            Ok(json!({ "sessionId": sid }))
                        }
                        Err(e) => Err((-32603, e)),
                    },
                    None => Err((-32602, format!("unknown session {sid:?}"))),
                }
            }
            "session/cancel" => {
                let sid = params.get("sessionId").and_then(Value::as_str).unwrap_or("");
                if let Some(sess) = sessions.lock().await.get(sid) {
                    sess.cancel.store(true, Ordering::SeqCst);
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
                let agent_opt = sessions.lock().await.get(&sid).map(|s| (s.agent.clone(), s.mcp.clone()));
                if let (Some((ag_arc, mcp)), Some(req_id)) = (agent_opt, id.clone()) {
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
                                if matches!(ev, AgentEvent::TurnEnd { .. }) {
                                    break;
                                }
                            }
                        });
                        let img_refs: Vec<(&str, &[u8])> = images
                            .iter()
                            .map(|(n, b)| (n.as_str(), b.as_slice()))
                            .collect();
                        let text = if ag.items.is_empty() { first_message_context(&ag, &mcp) + &text } else { text };
                        let res = ag.run_turn(&text, &img_refs).await;
                        let cancelled = ag.cancel.load(Ordering::SeqCst) || ag.meta.status == "interrupted";
                        // Every update goes out before the answer that ends the turn.
                        let _ = tokio::time::timeout(Duration::from_secs(2), fwd).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_servers_are_saved_where_bash_finds_them() {
        let dir = tempfile::tempdir().unwrap();
        let params = json!({ "mcpServers": [
            { "name": "files", "command": "npx", "args": ["-y", "x"], "env": [{ "name": "T", "value": "1" }] },
            { "name": "docs", "type": "http", "url": "https://example.com/mcp", "headers": [] }
        ] });
        assert_eq!(save_client_servers(dir.path(), &params).unwrap(), ["docs", "files"]);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("mcp.json")).unwrap()).unwrap();
        assert_eq!(saved["mcpServers"]["files"]["env"]["T"], "1");
        assert_eq!(saved["mcpServers"]["docs"]["url"], "https://example.com/mcp");
    }

    #[tokio::test]
    async fn cancel_does_not_wait_for_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Agent::open(&dir.path().join("sessions").join("s")).unwrap();
        let cancel = agent.cancel.clone();
        let sess = AcpSession { agent: Arc::new(tokio::sync::Mutex::new(agent)), cancel, mcp: Vec::new() };
        let turn = sess.agent.lock().await; // as a running turn holds it
        sess.cancel.store(true, Ordering::SeqCst);
        assert!(turn.cancel.load(Ordering::SeqCst));
    }
}
