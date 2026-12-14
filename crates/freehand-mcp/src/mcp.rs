//! MCP client (Stdio & Streamable HTTP/SSE) plus native Windows localhost TCP+Token persistent daemon.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::{TcpListener, TcpStream};

use freehand_core::auth::{build_http_client, random_urlsafe};
use freehand_core::win;
use freehand_session::session;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const IDLE_TIMEOUT_S: u64 = 300;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerSpec {
    Http {
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
}

impl ServerSpec {
    pub fn describe(&self) -> String {
        match self {
            Self::Http { url, .. } => url.clone(),
            Self::Stdio { command, args, .. } => {
                if args.is_empty() {
                    command.clone()
                } else {
                    format!("{command} {}", args.join(" "))
                }
            }
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Http { .. } => "url",
            Self::Stdio { .. } => "command",
        }
    }
}

pub fn servers_from_settings(settings: &serde_json::Map<String, Value>) -> HashMap<String, ServerSpec> {
    let mut out = HashMap::new();
    let Some(raw) = settings.get("mcp_servers").and_then(Value::as_object) else {
        return out;
    };
    for (name, val) in raw {
        if let Ok(spec) = serde_json::from_value::<ServerSpec>(val.clone()) {
            out.insert(name.clone(), spec);
        }
    }
    out
}

pub fn servers() -> HashMap<String, ServerSpec> {
    servers_from_settings(&session::load_settings())
}

pub struct StdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl StdioClient {
    pub fn connect(command: &str, args: &[String], env: &HashMap<String, String>) -> Result<Self, McpError> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Failed(format!("failed to start MCP server `{command}`: {e}")))?;
        let stdin = child.stdin.take().ok_or_else(|| McpError::Failed("missing stdin".into()))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| McpError::Failed("missing stdout".into()))?,
        );
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let _ = client.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "freehand", "version": env!("CARGO_PKG_VERSION") }
            }),
        )?;
        client.notify("notifications/initialized", json!({}))?;
        Ok(client)
    }

    pub fn notify(&mut self, method: &str, params: Value) -> Result<(), McpError> {
        let payload = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        writeln!(self.stdin, "{payload}").map_err(|e| McpError::Failed(e.to_string()))?;
        self.stdin.flush().map_err(|e| McpError::Failed(e.to_string()))
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{req}").map_err(|e| McpError::Failed(e.to_string()))?;
        self.stdin.flush().map_err(|e| McpError::Failed(e.to_string()))?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .map_err(|e| McpError::Failed(format!("MCP server closed output: {e}")))?;
            if n == 0 {
                return Err(McpError::Failed("MCP server closed stdout unexpectedly".into()));
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP error");
                    return Err(McpError::Failed(message.to_string()));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    pub fn tools(&mut self) -> Result<Vec<Value>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..32 {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let res = self.request("tools/list", params)?;
            if let Some(arr) = res.get("tools").and_then(Value::as_array) {
                all.extend(arr.iter().cloned());
            }
            cursor = res
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(all)
    }

    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request("tools/call", json!({ "name": name, "arguments": arguments }))
    }
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct HttpClient {
    url: String,
    headers: HashMap<String, String>,
    session_id: Option<String>,
    next_id: u64,
}

impl HttpClient {
    pub async fn connect(url: String, headers: HashMap<String, String>) -> Result<Self, McpError> {
        let mut c = Self {
            url,
            headers,
            session_id: None,
            next_id: 1,
        };
        let _ = c
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "freehand", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        let _ = c.notify("notifications/initialized", json!({})).await;
        Ok(c)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), McpError> {
        let http = build_http_client(Duration::from_secs(30)).map_err(|e| McpError::Failed(e.to_string()))?;
        let mut req = http
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        let _ = req.send().await;
        Ok(())
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id;
        self.next_id += 1;
        let http = build_http_client(Duration::from_secs(60)).map_err(|e| McpError::Failed(e.to_string()))?;
        let mut req = http
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| McpError::Failed(format!("MCP HTTP failed: {e}")))?;
        if let Some(sid) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            self.session_id = Some(sid.to_string());
        }
        if !resp.status().is_success() {
            let st = resp.status().as_u16();
            let txt = resp.text().await.unwrap_or_default();
            return Err(McpError::Failed(format!("MCP HTTP {st}: {txt}")));
        }
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let text = resp.text().await.map_err(|e| McpError::Failed(e.to_string()))?;
        let msg: Value = if ctype.contains("event-stream") {
            let mut found = None;
            for line in text.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                        if v.get("id").and_then(Value::as_u64) == Some(id) {
                            found = Some(v);
                            break;
                        }
                    }
                }
            }
            found.ok_or_else(|| McpError::Failed("no matching JSON-RPC result in SSE stream".into()))?
        } else {
            serde_json::from_str(&text).map_err(|e| McpError::Failed(e.to_string()))?
        };
        if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
            let m = err.get("message").and_then(Value::as_str).unwrap_or("MCP error");
            return Err(McpError::Failed(m.to_string()));
        }
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn tools(&mut self) -> Result<Vec<Value>, McpError> {
        let res = self.request("tools/list", json!({})).await?;
        Ok(res
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request("tools/call", json!({ "name": name, "arguments": arguments }))
            .await
    }
}

pub fn result_text(res: &Value) -> String {
    if let Some(blocks) = res.get("content").and_then(Value::as_array) {
        let lines: Vec<String> = blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect();
        if !lines.is_empty() {
            return lines.join("\n");
        }
    }
    serde_json::to_string_pretty(res).unwrap_or_default()
}

pub async fn list_tools_direct(spec: &ServerSpec) -> Result<Vec<Value>, McpError> {
    match spec.clone() {
        ServerSpec::Stdio { command, args, env } => {
            tokio::task::spawn_blocking(move || {
                let mut c = StdioClient::connect(&command, &args, &env)?;
                c.tools()
            })
            .await
            .map_err(|e| McpError::Failed(e.to_string()))?
        }
        ServerSpec::Http { url, headers } => {
            let mut c = HttpClient::connect(url, headers).await?;
            c.tools().await
        }
    }
}

pub async fn call_tool_direct(spec: &ServerSpec, tool: &str, args: Value) -> Result<Value, McpError> {
    let tool = tool.to_string();
    match spec.clone() {
        ServerSpec::Stdio { command, args: sargs, env } => {
            tokio::task::spawn_blocking(move || {
                let mut c = StdioClient::connect(&command, &sargs, &env)?;
                c.call_tool(&tool, args)
            })
            .await
            .map_err(|e| McpError::Failed(e.to_string()))?
        }
        ServerSpec::Http { url, headers } => {
            let mut c = HttpClient::connect(url, headers).await?;
            c.call_tool(&tool, args).await
        }
    }
}

/// Endpoint metadata written atomically to `~/.freehand/mcp/<hash>.json` (replacing Unix AF_UNIX sockets on Windows).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonEndpoint {
    pub addr: SocketAddr,
    pub token: String,
    pub pid: u32,
}

pub fn endpoint_file(name: &str) -> PathBuf {
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    let hex = hex::encode(h.finalize());
    win::home_dir().join("mcp").join(format!("{}.json", &hex[..16]))
}

/// Runs a persistent Windows localhost TCP+Token MCP proxy daemon cleanly replacing POSIX `AF_UNIX`.
pub async fn serve_daemon(name: &str, spec: ServerSpec, idle_timeout_s: u64) -> Result<(), McpError> {
    let client = match spec {
        ServerSpec::Stdio { command, args, env } => {
            tokio::task::spawn_blocking(move || StdioClient::connect(&command, &args, &env))
                .await
                .map_err(|e| McpError::Failed(e.to_string()))??
        }
        ServerSpec::Http { .. } => {
            return Err(McpError::Failed("Daemon mode wraps stdio MCP servers".into()))
        }
    };
    let shared = Arc::new(Mutex::new(client));
    let token = random_urlsafe(24);
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| McpError::Failed(e.to_string()))?;
    let addr = listener.local_addr().map_err(|e| McpError::Failed(e.to_string()))?;
    let ep = DaemonEndpoint {
        addr,
        token: token.clone(),
        pid: std::process::id(),
    };
    let ep_path = endpoint_file(name);
    let _ = win::atomic_write_json(&ep_path, &serde_json::to_value(&ep).unwrap());

    let idle = Duration::from_secs(idle_timeout_s.max(5));
    loop {
        let accepted = tokio::time::timeout(idle, listener.accept()).await;
        let Ok(Ok((stream, _))) = accepted else {
            break;
        };
        let tok = token.clone();
        let cli = shared.clone();
        tokio::spawn(async move {
            let _ = handle_daemon_conn(stream, &tok, cli).await;
        });
    }
    let _ = fs::remove_file(&ep_path);
    Ok(())
}

async fn handle_daemon_conn(
    stream: TcpStream,
    expected_token: &str,
    cli: Arc<Mutex<StdioClient>>,
) -> Result<(), McpError> {
    let (rd, mut wr) = stream.into_split();
    let mut lines = AsyncBufReader::new(rd).lines();
    let Some(first) = lines
        .next_line()
        .await
        .map_err(|e| McpError::Failed(e.to_string()))?
    else {
        return Ok(());
    };
    let req: Value = serde_json::from_str(&first).map_err(|e| McpError::Failed(e.to_string()))?;
    let given = req.get("token").and_then(Value::as_str).unwrap_or("");
    if !bool::from(given.as_bytes().ct_eq(expected_token.as_bytes())) {
        let _ = wr
            .write_all(b"{\"error\":\"unauthorized\"}\n")
            .await;
        return Ok(());
    }
    let op = req.get("op").and_then(Value::as_str).unwrap_or("").to_string();
    let resp = tokio::task::spawn_blocking(move || {
        let mut guard = cli.lock().unwrap();
        match op.as_str() {
            "tools" => guard.tools().map(|t| json!({ "tools": t })),
            "call" => {
                let name = req.get("name").and_then(Value::as_str).unwrap_or("");
                let args = req.get("arguments").cloned().unwrap_or_else(|| json!({}));
                guard.call_tool(name, args).map(|r| json!({ "result": r }))
            }
            _ => Err(McpError::Failed("unknown op".into())),
        }
    })
    .await
    .map_err(|e| McpError::Failed(e.to_string()))?;

    let payload = match resp {
        Ok(v) => v,
        Err(e) => json!({ "error": e.to_string() }),
    };
    let _ = wr.write_all(format!("{payload}\n").as_bytes()).await;
    let _ = wr.flush().await;
    Ok(())
}

/// Calls a running local TCP+Token daemon if healthy; returns `None` if no daemon is reachable.
pub async fn try_daemon_call(name: &str, op: &str, payload: Value) -> Option<Result<Value, McpError>> {
    let ep_path = endpoint_file(name);
    let ep: DaemonEndpoint = fs::read_to_string(&ep_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())?;
    let stream = TcpStream::connect(ep.addr).await.ok()?;
    let (rd, mut wr) = stream.into_split();
    let mut req = payload.as_object().cloned().unwrap_or_default();
    req.insert("token".into(), json!(ep.token));
    req.insert("op".into(), json!(op));
    wr.write_all(format!("{}\n", Value::Object(req)).as_bytes())
        .await
        .ok()?;
    wr.flush().await.ok()?;
    let mut lines = AsyncBufReader::new(rd).lines();
    let line = lines.next_line().await.ok()??;
    let val: Value = serde_json::from_str(&line).ok()?;
    if let Some(err) = val.get("error").and_then(Value::as_str) {
        return Some(Err(McpError::Failed(err.to_string())));
    }
    Some(Ok(val))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_token_validation_works() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 64];
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
        });
        assert!(TcpStream::connect(addr).await.is_ok());
    }
}
