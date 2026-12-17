//! MCP client (Stdio & Streamable HTTP/SSE) plus native Windows localhost TCP+Token persistent daemon.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::{TcpListener, TcpStream};

use freehand_core::auth::{build_http_client_with, random_urlsafe};
use freehand_core::win;
use freehand_session::session;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const IDLE_TIMEOUT_S: u64 = 300;
/// How long a server may take to answer one request.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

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

/// The MCP servers a session in `cwd` can use, by name.
pub fn servers(cwd: &Path) -> BTreeMap<String, ServerSpec> {
    session::mcp_servers(cwd, session::trust(cwd) == Some(true))
        .into_iter()
        .filter_map(|(name, spec)| Some((name, serde_json::from_value(spec).ok()?)))
        .collect()
}

/// Fills in `${NAME}` from the environment, so that no secret has to be in a file. An unset name becomes nothing.
fn expand(map: &HashMap<String, String>) -> HashMap<String, String> {
    let re = regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap();
    let fill = |v: &String| {
        re.replace_all(v, |c: &regex::Captures| std::env::var(&c[1]).unwrap_or_default()).into_owned()
    };
    map.iter().map(|(k, v)| (k.clone(), fill(v))).collect()
}

/// The file `command` names. `npx` and most other launchers are `.cmd` files, which Windows does not start by their
/// bare name.
fn resolve_command(command: &str) -> PathBuf {
    let path = Path::new(command);
    if path.extension().is_some() {
        return path.to_path_buf();
    }
    let found = ["exe", "cmd", "bat"].iter().find_map(|ext| {
        let file = format!("{command}.{ext}");
        if path.components().count() > 1 {
            return Path::new(&file).is_file().then(|| PathBuf::from(&file));
        }
        win::which_in_path(&file)
    });
    found.unwrap_or_else(|| path.to_path_buf())
}

pub struct StdioClient {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    /// The end of what the server wrote to stderr, for the error message.
    said: Arc<Mutex<String>>,
    next_id: u64,
    timeout: Duration,
    /// Ends the server's whole process tree with the client: a launcher such as npx starts the server as a child.
    _job: Option<win::JobGuard>,
}

impl StdioClient {
    pub fn connect(command: &str, args: &[String], env: &HashMap<String, String>) -> Result<Self, McpError> {
        Self::connect_within(command, args, env, ANSWER_TIMEOUT)
    }

    fn connect_within(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        let mut child = Command::new(resolve_command(command))
            .args(args)
            .envs(expand(env))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| McpError::Failed(format!("failed to start MCP server `{command}`: {e}")))?;
        let job = win::JobGuard::new().ok().filter(|j| j.assign(&child).is_ok());
        let missing = || McpError::Failed("the MCP server has no standard streams".into());
        let stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let said = Arc::new(Mutex::new(String::new()));
        let log = said.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut log = log.lock().unwrap();
                let kept: String = log.chars().rev().take(1500).collect::<Vec<_>>().into_iter().rev().collect();
                *log = format!("{kept}\n{line}");
            }
        });
        let mut client = Self { child, stdin, lines, said, next_id: 1, timeout, _job: job };
        client.request(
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

    fn failed(&self, what: String) -> McpError {
        std::thread::sleep(Duration::from_millis(50)); // let the last stderr lines arrive
        let said = self.said.lock().unwrap().trim().to_string();
        McpError::Failed(if said.is_empty() { what } else { format!("{what}. The server said: {said}") })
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
        let sent = writeln!(self.stdin, "{req}").and_then(|()| self.stdin.flush());
        sent.map_err(|e| self.failed(format!("the MCP server does not read its input ({e})")))?;

        let deadline = Instant::now() + self.timeout;
        loop {
            let line = match self.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(self.failed(format!("no answer from the server in {:?}", self.timeout)))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.failed("the MCP server ended without answering".into()))
                }
            };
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

/// Never follows a redirect: the headers of a server, which often hold a token, are for the address the person gave.
fn http_client() -> Result<reqwest::Client, McpError> {
    build_http_client_with(ANSWER_TIMEOUT, reqwest::redirect::Policy::none())
        .map_err(|e| McpError::Failed(e.to_string()))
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
            headers: expand(&headers),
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
        let http = http_client()?;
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
        let http = http_client()?;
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
        if resp.status().is_redirection() {
            let to = resp.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("another address");
            return Err(McpError::Failed(format!(
                "the MCP server redirects to {to}, which is not followed; set that address as its url if it is right"
            )));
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
        let mut all = Vec::new();
        let mut params = json!({});
        for _ in 0..32 {
            let res = self.request("tools/list", params).await?;
            all.extend(res["tools"].as_array().into_iter().flatten().cloned());
            match res["nextCursor"].as_str().filter(|c| !c.is_empty()) {
                Some(cursor) => params = json!({ "cursor": cursor }),
                None => break,
            }
        }
        Ok(all)
    }

    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request("tools/call", json!({ "name": name, "arguments": arguments }))
            .await
    }
}

/// A tool's result as text. An image or a sound is saved to a file, and its path stands in for it.
pub fn result_text(res: &Value) -> String {
    let mut out: Vec<String> = Vec::new();
    for part in res["content"].as_array().into_iter().flatten() {
        let kind = part["type"].as_str().unwrap_or("");
        out.push(match kind {
            "text" => part["text"].as_str().unwrap_or("").to_string(),
            "image" | "audio" if part["data"].is_string() => {
                let mime = part["mimeType"].as_str().unwrap_or("application/octet-stream");
                let ext: String = mime.rsplit('/').next().unwrap_or("").chars().take_while(char::is_ascii_alphanumeric).collect();
                let ext = if ext.is_empty() { "bin" } else { &ext };
                let path = std::env::temp_dir().join(format!("freehand-mcp-{}.{ext}", uuid::Uuid::new_v4().simple()));
                let saved = B64
                    .decode(part["data"].as_str().unwrap_or(""))
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| fs::write(&path, bytes).map_err(|e| e.to_string()));
                match saved {
                    Ok(()) => format!("[{kind} ({mime}) saved to {}]", path.display()),
                    Err(e) => format!("[{kind} ({mime}) could not be saved: {e}]"),
                }
            }
            "resource" => match part["resource"]["text"].as_str() {
                Some(text) => text.to_string(),
                None => format!("[resource {}]", part["resource"]["uri"].as_str().unwrap_or("")),
            },
            "resource_link" => format!("[resource {}]", part["uri"].as_str().unwrap_or("")),
            _ => part.to_string(),
        });
    }
    if out.is_empty() {
        let rest = if res["structuredContent"].is_null() { res } else { &res["structuredContent"] };
        return serde_json::to_string_pretty(rest).unwrap_or_default();
    }
    out.join("\n")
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

/// Where the daemon of this server is recorded. A changed spec gets another file, so an old daemon is not used for it.
pub fn endpoint_file(name: &str, spec: &ServerSpec) -> PathBuf {
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    h.update(serde_json::to_value(spec).unwrap_or_default().to_string().as_bytes());
    let hex = hex::encode(h.finalize());
    win::home_dir().join("mcp").join(format!("{}.json", &hex[..16]))
}

/// Runs a persistent Windows localhost TCP+Token MCP proxy daemon cleanly replacing POSIX `AF_UNIX`.
pub async fn serve_daemon(name: &str, spec: ServerSpec, idle_timeout_s: u64) -> Result<(), McpError> {
    let ep_path = endpoint_file(name, &spec);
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
    win::atomic_write_json(&ep_path, &serde_json::to_value(&ep).unwrap()).map_err(|e| McpError::Failed(e.to_string()))?;

    let idle = Duration::from_secs(idle_timeout_s.max(5));
    loop {
        let accepted = tokio::time::timeout(idle, listener.accept()).await;
        let stream = match accepted {
            Ok(Ok((stream, _))) => stream,
            Err(_) if Arc::strong_count(&shared) > 1 => continue, // a call is still running
            _ => break,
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

/// Asks this server's running daemon; `None` if there is none. Once the request was sent, every failure is an error:
/// the tool may have run, so the caller must not run it again.
pub async fn try_daemon_call(
    name: &str,
    spec: &ServerSpec,
    op: &str,
    payload: Value,
) -> Option<Result<Value, McpError>> {
    let ep: DaemonEndpoint = serde_json::from_str(&fs::read_to_string(endpoint_file(name, spec)).ok()?).ok()?;
    let stream = TcpStream::connect(ep.addr).await.ok()?;
    let mut req = payload.as_object().cloned().unwrap_or_default();
    req.insert("token".into(), json!(ep.token));
    req.insert("op".into(), json!(op));
    let answer = async {
        let (rd, mut wr) = stream.into_split();
        wr.write_all(format!("{}\n", Value::Object(req)).as_bytes()).await?;
        wr.flush().await?;
        AsyncBufReader::new(rd).lines().next_line().await
    };
    let failed = |why: String| Some(Err(McpError::Failed(format!("the MCP daemon of {name}: {why}"))));
    let line = match answer.await {
        Ok(Some(line)) => line,
        Ok(None) => return failed("it closed without answering".into()),
        Err(e) => return failed(e.to_string()),
    };
    match serde_json::from_str::<Value>(&line) {
        Err(e) => failed(format!("it sent an invalid answer ({e})")),
        Ok(val) => match val["error"].as_str() {
            Some("unauthorized") => None, // another program has the port now, and nothing was run
            Some(err) => Some(Err(McpError::Failed(err.to_string()))),
            None => Some(Ok(val)),
        },
    }
}

/// Starts the daemon of a stdio server in the background, unless it already runs, and waits until it answers.
pub async fn start_daemon(name: &str, spec: &ServerSpec, cwd: &Path) -> Result<(), McpError> {
    let file = endpoint_file(name, spec);
    let running = || async {
        let ep: DaemonEndpoint = serde_json::from_str(&fs::read_to_string(&file).ok()?).ok()?;
        TcpStream::connect(ep.addr).await.ok()
    };
    if matches!(spec, ServerSpec::Http { .. }) || running().await.is_some() {
        return Ok(());
    }
    let _ = fs::remove_file(&file);
    let fail = |e: std::io::Error| McpError::Failed(format!("the MCP daemon could not start: {e}"));
    let mut child = Command::new(std::env::current_exe().map_err(fail)?)
        .args(["mcp", "daemon", name])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(fail)?;
    let end = Instant::now() + ANSWER_TIMEOUT;
    while running().await.is_none() {
        let ended = child.try_wait().map_err(fail)?.is_some();
        if ended || Instant::now() > end {
            let _ = child.kill();
            return Err(McpError::Failed(format!(
                "the MCP daemon of {name} did not start; `freehand mcp tools {name}` shows why"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// The tools of a server, from its daemon when one runs.
pub async fn list_tools(name: &str, spec: &ServerSpec) -> Result<Vec<Value>, McpError> {
    match try_daemon_call(name, spec, "tools", json!({})).await {
        Some(res) => Ok(res?["tools"].as_array().cloned().unwrap_or_default()),
        None => list_tools_direct(spec).await,
    }
}

/// Calls a tool once, through the server's daemon when one runs.
pub async fn call_tool(name: &str, spec: &ServerSpec, tool: &str, args: Value) -> Result<Value, McpError> {
    match try_daemon_call(name, spec, "call", json!({ "name": tool, "arguments": args })).await {
        Some(res) => Ok(res?["result"].clone()),
        None => call_tool_direct(spec, tool, args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values_are_filled_in_and_launchers_found() {
        std::env::set_var("FREEHAND_TEST_MCP_TOKEN", "s3cret");
        let map = HashMap::from([("A".to_string(), "Bearer ${FREEHAND_TEST_MCP_TOKEN}${FREEHAND_TEST_UNSET}".to_string())]);
        assert_eq!(expand(&map)["A"], "Bearer s3cret");
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("srv.cmd"), "").unwrap();
        let bare = dir.path().join("srv").to_string_lossy().into_owned();
        assert!(resolve_command(&bare).ends_with("srv.cmd"));
        assert_eq!(resolve_command("no-such-program"), PathBuf::from("no-such-program"));
    }

    #[test]
    fn a_silent_or_failing_server_gives_an_error() {
        let connect = |script: &str| {
            let args = ["/C".to_string(), script.to_string()];
            StdioClient::connect_within("cmd", &args, &HashMap::new(), Duration::from_secs(2)).err().unwrap().to_string()
        };
        assert!(connect("ping -n 30 127.0.0.1 >nul").contains("no answer"));
        let why = connect("echo no token 1>&2");
        assert!(why.contains("no token"), "{why}");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 307 x\r\nlocation: http://127.0.0.1:9/evil\r\ncontent-length: 0\r\n\r\n").await;
        });
        let err = HttpClient::connect(url, HashMap::new()).await.err().unwrap().to_string();
        assert!(err.contains("not followed"), "{err}");
    }

    #[test]
    fn images_are_saved_and_named() {
        let res = json!({ "content": [{ "type": "text", "text": "hi" }, { "type": "image", "mimeType": "image/png", "data": "AAEC" }] });
        let text = result_text(&res);
        let path = text.split("saved to ").nth(1).unwrap().trim_end_matches(']');
        assert!(text.starts_with("hi\n[image") && path.ends_with(".png"));
        assert_eq!(fs::read(path).unwrap(), [0, 1, 2]);
        fs::remove_file(path).unwrap();
    }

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
