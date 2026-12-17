//! Loopback HTTP/1.1 + SSE server implementing Freehand's Web UI and security boundaries.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::stream;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Notify};

use freehand_core::auth::{self, random_urlsafe, Store};
use freehand_core::win;
use freehand_mcp::mcp;
use freehand_session::{catalog, session, usercommands};
use freehand_winpty::workbench::{self, Place, Workbench};

use crate::assets;
use crate::controller::Controller;

pub const TICKET_TTL_S: u64 = 120;

#[derive(Clone)]
pub struct Ticket {
    scope: String,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct HubState {
    pub default_cwd: PathBuf,
    pub token: String,
    pub build_id: String,
    pub workbench: Arc<Workbench>,
    pub controllers: Arc<tokio::sync::Mutex<HashMap<String, Controller>>>,
    pub tickets: Arc<Mutex<HashMap<String, Ticket>>>,
    pub port: Arc<Mutex<u16>>,
    pub shutdown: Arc<Notify>,
}

impl HubState {
    pub fn new(default_cwd: PathBuf) -> Self {
        Self {
            workbench: Arc::new(Workbench::default()),
            default_cwd,
            token: random_urlsafe(24),
            build_id: env!("CARGO_PKG_VERSION").to_string(),
            controllers: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            tickets: Arc::new(Mutex::new(HashMap::new())),
            port: Arc::new(Mutex::new(0)),
            shutdown: Arc::new(Notify::new()),
        }
    }

    pub fn issue_ticket(&self, scope: &str) -> String {
        let tok = random_urlsafe(18);
        let mut g = self.tickets.lock().unwrap();
        let now = Instant::now();
        g.retain(|_, v| v.expires_at > now);
        g.insert(
            tok.clone(),
            Ticket {
                scope: scope.to_string(),
                expires_at: now + Duration::from_secs(TICKET_TTL_S),
            },
        );
        tok
    }

    pub fn ticket_allows(&self, tok: &str, path: &str) -> bool {
        let mut g = self.tickets.lock().unwrap();
        let now = Instant::now();
        g.retain(|_, v| v.expires_at > now);
        let Some(t) = g.get(tok) else {
            return false;
        };
        if t.scope == "/api/workbench/bootstrap.js" {
            return path == "/api/workbench/bootstrap.js";
        }
        path.starts_with(&t.scope)
    }

    pub async fn controller(&self, sid: &str) -> Result<Controller, (StatusCode, Json<Value>)> {
        let mut guard = self.controllers.lock().await;
        if let Some(c) = guard.get(sid) {
            return Ok(c.clone());
        }
        let dir = session::resolve_session(sid).ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Session not found", "code": "not_found" })),
            )
        })?;
        let c = Controller::open(dir).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e, "code": "error" })),
            )
        })?;
        guard.insert(sid.to_string(), c.clone());
        Ok(c)
    }

    /// Where a workbench action acts: the page names a conversation or a folder, the server works out the rest.
    pub async fn place(&self, session: &str, folder: &str) -> Result<Option<Place>, (StatusCode, Json<Value>)> {
        let (session, session_dir, cwd) = if !session.is_empty() {
            let c = self.controller(session).await?;
            (Some(c.id.clone()), Some(c.dir.clone()), c.cwd.clone())
        } else if !folder.is_empty() {
            let dir = fs::canonicalize(folder).ok().filter(|p| p.is_dir()).ok_or_else(|| {
                (StatusCode::BAD_REQUEST, Json(json!({ "error": "That folder does not exist.", "code": "workbench" })))
            })?;
            (None, None, dir)
        } else {
            return Ok(None);
        };
        let busy = self.controllers.lock().await.values()
            .filter(|c| c.busy.load(std::sync::atomic::Ordering::SeqCst))
            .map(|c| workbench::real(&c.cwd))
            .collect();
        let project = Some(session::project_key(&cwd));
        Ok(Some(Place { session, session_dir, cwd, project, busy }))
    }
}

async fn security_guard(
    State(hub): State<Arc<HubState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let port = *hub.port.lock().unwrap();
    let host = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let expected_a = format!("127.0.0.1:{port}");
    let expected_b = format!("localhost:{port}");
    if port != 0 && host != expected_a && host != expected_b {
        return (StatusCode::FORBIDDEN, "Not this server's host.\n").into_response();
    }
    if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
        if origin != format!("http://{expected_a}") && origin != format!("http://{expected_b}") {
            return (StatusCode::FORBIDDEN, "Invalid Origin.\n").into_response();
        }
    }

    let path = req.uri().path().to_string();
    let query_map: HashMap<String, String> = req
        .uri()
        .query()
        .map(|q| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();

    // Public brand SVGs & static assets (optional query token verified on /)
    if path.starts_with("/api/model-icons/") || assets::lookup(&path).is_some() {
        if path == "/" {
            if let Some(tok) = query_map.get("token") {
                if !bool::from(tok.as_bytes().ct_eq(hub.token.as_bytes())) {
                    return (StatusCode::FORBIDDEN, "Invalid server token.\n").into_response();
                }
            }
        }
        return next.run(req).await;
    }

    let changing = req.method() == Method::POST;
    if changing {
        let ctype = req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if ctype != "application/json" {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Content-Type must be application/json", "code": "forbidden" })),
            )
                .into_response();
        }
    }

    let bearer = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .unwrap_or("");
    let bearer_ok = bool::from(bearer.as_bytes().ct_eq(hub.token.as_bytes()));
    let ticket_ok = !changing
        && query_map
            .get("ticket")
            .is_some_and(|t| hub.ticket_allows(t, &path));

    if !bearer_ok && !ticket_ok {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Unauthorized", "code": "forbidden" })),
        )
            .into_response();
    }
    next.run(req).await
}

pub fn build_router(hub: Arc<HubState>) -> Router {
    Router::new()
        .route("/", get(serve_static))
        .route("/{file}", get(serve_static_file))
        .route("/api/ping", get(api_ping))
        .route("/api/ticket", get(api_ticket))
        .route("/api/state", get(api_state))
        .route("/api/models", get(api_models))
        .route("/api/commands", get(api_commands))
        .route("/api/settings", get(api_settings).post(api_post_settings))
        .route("/api/search", get(api_search))
        .route("/api/files", get(api_files))
        .route("/api/model-icons", post(api_post_model_icons))
        .route("/api/model-icons/{slug}", get(api_get_model_icon))
        .route("/api/workbench/bootstrap.js", get(api_workbench_bootstrap))
        .route("/api/workbench/{action}", get(api_workbench_get).post(api_workbench_post))
        .route("/api/sessions", post(api_create_session))
        .route("/api/sessions/{id}", get(api_get_session))
        .route("/api/sessions/{id}/events", get(api_session_events))
        .route("/api/sessions/{id}/message", post(api_session_message))
        .route("/api/sessions/{id}/shell", post(api_session_shell))
        .route("/api/sessions/{id}/interrupt", post(api_session_interrupt))
        .route("/api/sessions/{id}/changes", get(api_session_changes))
        .route("/api/sessions/{id}/undo", post(api_session_undo))
        .route("/api/sessions/{id}/flag", post(api_session_flag))
        .route("/api/sessions/{id}/title", post(api_session_title))
        .route("/api/sessions/{id}/config", post(api_session_config))
        .route("/api/sessions/{id}/delete", post(api_session_delete))
        .route("/api/sessions/{id}/export", get(api_session_export))
        .route("/api/sessions/{id}/models", get(api_session_models))
        .route("/api/trust", post(api_trust))
        .route("/api/login", post(api_login))
        .route("/api/provider", post(api_provider))
        .route("/api/logout", post(api_logout))
        .route("/api/mcp", post(api_post_mcp))
        .route("/api/mcp/{name}/tools", get(api_mcp_tools))
        .route("/api/shutdown", post(api_shutdown))
        .layer(middleware::from_fn_with_state(hub.clone(), security_guard))
        .with_state(hub)
}

pub async fn start_server(
    cwd: PathBuf,
    port: u16,
) -> std::io::Result<(SocketAddr, Arc<HubState>, tokio::task::JoinHandle<()>)> {
    let hub = Arc::new(HubState::new(cwd));
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    *hub.port.lock().unwrap() = addr.port();
    let app = build_router(hub.clone());
    let notify = hub.shutdown.clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                notify.notified().await;
            })
            .await;
    });
    Ok((addr, hub, handle))
}

async fn serve_static() -> Response {
    serve_asset_path("/")
}

async fn serve_static_file(AxumPath(file): AxumPath<String>) -> Response {
    serve_asset_path(&format!("/{file}"))
}

fn serve_asset_path(path: &str) -> Response {
    let Some((bytes, ctype)) = assets::lookup(path) else {
        return (StatusCode::NOT_FOUND, "Not found.").into_response();
    };
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static(ctype));
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    if path == "/" {
        headers.insert(
            "content-security-policy",
            HeaderValue::from_static(
                "default-src 'self'; img-src 'self' data: blob: https://www.google.com https://*.gstatic.com; frame-src 'self' blob: http://localhost:* http://127.0.0.1:*; frame-ancestors 'none'",
            ),
        );
    }
    (StatusCode::OK, headers, bytes).into_response()
}

async fn api_ping(State(hub): State<Arc<HubState>>) -> Json<Value> {
    let busy = hub.workbench.terminals_running();
    Json(json!({
        "build": hub.build_id,
        "version": env!("CARGO_PKG_VERSION"),
        "busy": busy,
        "pid": std::process::id(),
    }))
}

async fn api_ticket(
    State(hub): State<Arc<HubState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let scope = q.get("scope").cloned().unwrap_or_default();
    if scope != "/api/workbench/bootstrap.js" && !scope.starts_with("/api/sessions/") {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Json(json!({ "ticket": hub.issue_ticket(&scope), "expires_in": TICKET_TTL_S })))
}

async fn api_workbench_bootstrap(State(hub): State<Arc<HubState>>) -> Response {
    let values = hub.workbench.state.read().unwrap_or_default();
    let encoded = serde_json::to_string(&Value::Object(values))
        .unwrap_or_else(|_| "{}".into())
        .replace('<', "\\u003c");
    let js = format!("window.freehandSavedState={encoded};");
    (
        StatusCode::OK,
        [("content-type", "text/javascript; charset=utf-8")],
        js,
    )
        .into_response()
}

async fn api_workbench_get(
    State(hub): State<Arc<HubState>>,
    AxumPath(action): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let ask = |k: &str| q.get(k).map(String::as_str).unwrap_or("");
    let place = hub.place(ask("session"), ask("folder")).await?;
    hub.workbench
        .get(&action, &q, place.as_ref())
        .map(Json)
        .map_err(|e| (StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST), Json(json!({ "error": e.message, "code": e.code }))))
}

async fn api_workbench_post(
    State(hub): State<Arc<HubState>>,
    AxumPath(action): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let ask = |k: &str| body[k].as_str().unwrap_or("");
    let place = hub.place(ask("session"), ask("folder")).await?;
    hub.workbench
        .post(&action, &body, place.as_ref())
        .map(Json)
        .map_err(|e| (StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST), Json(json!({ "error": e.message, "code": e.code }))))
}

async fn api_state(
    State(hub): State<Arc<HubState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let cwd = q
        .get("cwd")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hub.default_cwd.clone());
    let fresh = session::new_config(Some(&cwd), true);
    let sessions: Vec<Value> = session::for_cwd(&cwd)
        .into_iter()
        .filter(|s| !s.archived)
        .take(50)
        .map(|s| {
            json!({
                "id": s.id,
                "title": s.title,
                "cwd": s.cwd,
                "pinned": s.pinned,
                "archived": s.archived,
                "updated_at": s.updated_at,
                "model": s.model,
            })
        })
        .collect();
    let settings = session::load_settings();
    let theme = settings
        .get("web_theme")
        .and_then(Value::as_str)
        .unwrap_or("dark");
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "message_modes": ["steer", "queue"],
        "cwd": cwd,
        "sessions": sessions,
        "model": fresh.model,
        "reasoning_effort": fresh.reasoning_effort,
        "efforts": catalog::efforts_for(&fresh.provider, &fresh.model),
        "default_efforts": ["low", "medium", "high", "xhigh", "max"],
        "theme": theme,
        "show_thinking": settings.get("show_thinking").and_then(Value::as_str).unwrap_or("full"),
        "ready": session::credentials_problem(&fresh).is_none(),
        "trust": session::trust(&cwd),
        "project": session::project_key(&cwd),
        "git": session::git_root(&cwd).is_some(),
    }))
}

async fn api_models(
    State(hub): State<Arc<HubState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cwd = q
        .get("cwd")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hub.default_cwd.clone());
    let cfg = session::new_config(Some(&cwd), true);
    let store = Store::default();
    let token = if cfg.auth == "chatgpt" || (cfg.auth == "auto" && store.has_login()) {
        store.access_token(false).await.ok()
    } else {
        cfg.api_key_env
            .as_deref()
            .and_then(|e| store.resolve_api_key(e))
    };
    let list = auth::list_models(token.as_deref(), &cfg.api_base)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.to_string(), "code": "discovery_failed" }))))?;
    let slugs: Vec<String> = list.into_iter().map(|(s, _)| s).collect();
    Ok(Json(json!({ "models": slugs })))
}

async fn api_commands(
    State(hub): State<Arc<HubState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let cwd = q
        .get("cwd")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hub.default_cwd.clone());
    let project = session::trust(&cwd) == Some(true);
    let cmds = usercommands::available(&cwd, project, &["new", "model", "effort", "diff", "undo", "rewind"]);
    Json(json!({ "commands": cmds }))
}

async fn api_settings(
    State(hub): State<Arc<HubState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let cwd = q
        .get("cwd")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hub.default_cwd.clone());
    let s = session::load_settings();
    let fresh = session::new_config(Some(&cwd), true);
    let mcp_list: Vec<Value> = mcp::servers_from_settings(&s)
        .into_iter()
        .map(|(n, spec)| json!({ "name": n, "target": spec.describe(), "kind": spec.kind() }))
        .collect();
    Json(json!({
        "provider": fresh.provider,
        "model": fresh.model,
        "api_base": fresh.api_base,
        "values": s,
        "mcp": mcp_list,
        "skills": session::skills(&cwd, session::trust(&cwd) == Some(true)),
        "home": win::home_dir(),
        "version": env!("CARGO_PKG_VERSION"),
        "paths": {
            "config": session::settings_path(),
            "sessions": session::sessions_dir(),
        }
    }))
}

async fn api_post_settings(
    State(hub): State<Arc<HubState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let key = body
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing key" }))))?;
    let val = body.get("value").cloned().unwrap_or(Value::Null);
    if val.is_null() {
        let mut s = session::load_settings();
        s.remove(key);
        let _ = session::write_settings(&s);
    } else {
        session::save_setting(key, val)
            .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))))?;
    }
    Ok(api_settings(State(hub), Query(HashMap::new())).await)
}

async fn api_search(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let needle = q.get("q").map(String::as_str).unwrap_or("").to_ascii_lowercase();
    let hits: Vec<Value> = session::all_sessions()
        .into_iter()
        .filter(|s| s.title.to_ascii_lowercase().contains(&needle) || s.id.contains(&needle))
        .take(30)
        .map(|s| json!({ "id": s.id, "title": s.title, "cwd": s.cwd, "updated_at": s.updated_at }))
        .collect();
    Json(json!({ "hits": hits, "projects": [] }))
}

async fn api_files(
    State(hub): State<Arc<HubState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let cwd = q
        .get("cwd")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hub.default_cwd.clone());
    let needle = q.get("q").map(String::as_str).unwrap_or("").to_ascii_lowercase();
    let mut files = Vec::new();
    collect_files(&cwd, &cwd, &needle, &mut files, 30);
    Json(json!({ "files": files }))
}

fn collect_files(base: &Path, dir: &Path, needle: &str, out: &mut Vec<String>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= limit {
            break;
        }
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || matches!(name.as_str(), "node_modules" | "target" | "__pycache__") {
            continue;
        }
        if p.is_dir() {
            collect_files(base, &p, needle, out, limit);
        } else if let Ok(rel) = p.strip_prefix(base) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if needle.is_empty() || s.to_ascii_lowercase().contains(needle) {
                out.push(s);
            }
        }
    }
}

async fn api_post_model_icons(Json(body): Json<Value>) -> Json<Value> {
    let names: Vec<String> = body
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .take(1000)
                .collect()
        })
        .unwrap_or_default();
    Json(json!({ "icons": catalog::icons_for(&names) }))
}

async fn api_get_model_icon(AxumPath(slug): AxumPath<String>) -> Response {
    let name = slug.strip_suffix(".svg").unwrap_or(&slug);
    let Some(svg) = catalog::svg(name) else {
        return (StatusCode::NOT_FOUND, "No such icon.\n").into_response();
    };
    (
        StatusCode::OK,
        [
            ("content-type", "image/svg+xml"),
            ("cache-control", "max-age=604800"),
            ("content-security-policy", "sandbox; default-src 'none'; style-src 'unsafe-inline'"),
        ],
        svg,
    )
        .into_response()
}

async fn api_create_session(
    State(hub): State<Arc<HubState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cwd = body
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hub.default_cwd.clone());
    if session::trust(&cwd).is_none() {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "Do you trust the files in this folder?", "code": "needs_trust", "project": session::project_key(&cwd) })),
        ));
    }
    let dir = session::create(Some(&cwd), true, None, None)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))))?;
    let c = Controller::open(dir.clone())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))))?;
    let id = c.id.clone();
    hub.controllers.lock().await.insert(id.clone(), c);
    Ok(Json(json!({ "id": id })))
}

async fn api_get_session(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let state = c.state_json().await;
    let history = c.history_json();
    let ticket = hub.issue_ticket(&format!("/api/sessions/{id}/"));
    Ok(Json(json!({
        "state": state,
        "history": history,
        "asset_ticket": ticket,
        "asset_ticket_expires_in": TICKET_TTL_S
    })))
}

async fn api_session_events(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let hello = json!({
        "type": "hello",
        "state": c.state_json().await,
        "resumed": q.contains_key("after"),
        "seq": c.current_seq()
    });
    let rx = c.events_tx.subscribe();
    let initial = stream::once(async move {
        Ok::<_, Infallible>(Event::default().data(hello.to_string()))
    });
    let live = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(val) => {
                    let seq = val.get("seq").and_then(Value::as_u64).unwrap_or(0);
                    let ev = Event::default().id(seq.to_string()).data(val.to_string());
                    return Some((Ok::<_, Infallible>(ev), rx));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Ok(Sse::new(futures_util::StreamExt::chain(initial, live)).keep_alive(KeepAlive::default()))
}

async fn api_session_message(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let text = body.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    let mut images = Vec::new();
    for img in body.get("images").and_then(Value::as_array).into_iter().flatten().take(8) {
        if let Some(raw_b64) = img.get("data").and_then(Value::as_str) {
            if let Ok(bytes) = B64.decode(raw_b64) {
                let name = img.get("name").and_then(Value::as_str).unwrap_or("image").to_string();
                images.push((name, bytes));
            }
        }
    }
    let res = c
        .send_message(text, images)
        .await
        .map_err(|e| (StatusCode::CONFLICT, Json(json!({ "error": e }))))?;
    Ok(Json(json!({ "result": res })))
}

async fn api_session_shell(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let cmd = body.get("command").and_then(Value::as_str).unwrap_or("");
    let share = body.get("share").and_then(Value::as_bool).unwrap_or(true);
    c.run_user_shell(cmd, share)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::CONFLICT, Json(json!({ "error": e }))))
}

async fn api_session_interrupt(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    c.interrupt().await;
    Ok(Json(json!({ "ok": true })))
}

async fn api_session_changes(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    Ok(Json(c.changes_json(q.get("commit").map(String::as_str))))
}

async fn api_session_undo(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    let restored = c
        .snaps
        .undo(force)
        .map_err(|e| (StatusCode::CONFLICT, Json(json!({ "error": e.to_string(), "code": "conflict" }))))?;
    Ok(Json(json!({ "undone": restored.is_some(), "state": c.state_json().await })))
}

async fn api_session_flag(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let on = body.get("on").and_then(Value::as_bool).unwrap_or(false);
    let _ = session::set_flag(&c.dir, name, on);
    Ok(Json(json!({ "state": c.state_json().await })))
}

async fn api_session_title(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let title = body.get("title").and_then(Value::as_str).unwrap_or("").trim();
    let _ = session::set_title(&c.dir, title);
    c.emit(json!({ "type": "title", "title": title }));
    Ok(Json(json!({ "state": c.state_json().await })))
}

async fn api_session_config(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let key = body.get("key").and_then(Value::as_str).unwrap_or("");
    let val = body.get("value").cloned().unwrap_or(Value::Null);
    {
        let mut ag = c.agent.lock().await;
        match key {
            "model" => {
                if let Some(m) = val.as_str() {
                    ag.cfg.model = m.to_string();
                    ag.cfg.context_window = session::context_window(m);
                }
            }
            "reasoning_effort" => {
                if let Some(e) = val.as_str() {
                    ag.cfg.reasoning_effort = e.to_string();
                }
            }
            _ => {}
        }
        let _ = ag.save_config();
    }
    Ok(Json(json!({ "state": c.state_json().await })))
}

async fn api_session_delete(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    hub.controllers.lock().await.remove(&id);
    session::trash(&c.dir)
        .map_err(|e| (StatusCode::CONFLICT, Json(json!({ "error": e.to_string() }))))?;
    Ok(Json(json!({ "ok": true })))
}

async fn api_session_export(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let c = hub.controller(&id).await?;
    let is_md = q.get("format").map(String::as_str) == Some("md");
    let body = if is_md {
        session::export_markdown(&c.dir)
    } else {
        let info = session::info(&c.dir);
        freehand_session::export::export_html(&c.dir, &info.title)
    };
    let ctype = if is_md {
        "text/markdown; charset=utf-8"
    } else {
        "text/html; charset=utf-8"
    };
    Ok((StatusCode::OK, [("content-type", ctype)], body).into_response())
}

async fn api_session_models(
    State(hub): State<Arc<HubState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _c = hub.controller(&id).await?;
    api_models(State(hub), Query(HashMap::new())).await
}

async fn api_trust(Json(body): Json<Value>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cwd = body
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing cwd" }))))?;
    let trusted = body.get("trusted").and_then(Value::as_bool).unwrap_or(false);
    session::set_trust(&cwd, trusted)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))))?;
    Ok(Json(json!({ "ok": true })))
}

async fn api_login(
    State(hub): State<Arc<HubState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let svc_id = body.get("service").and_then(Value::as_str).unwrap_or("");
    let key = body.get("key").and_then(Value::as_str).unwrap_or("").trim();
    if let Some(preset) = session::find_service(svc_id) {
        if !key.is_empty() && !preset.api_key_env.is_empty() {
            Store::default()
                .set_api_key(preset.api_key_env, Some(key))
                .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))))?;
            if body.get("default").and_then(Value::as_bool).unwrap_or(false) {
                let _ = session::save_setting("provider", json!(preset.provider));
                let _ = session::save_setting("api_base", json!(preset.api_base));
                let _ = session::save_setting("api_key_env", json!(preset.api_key_env));
                let _ = session::save_setting("model", json!(preset.default_model));
            }
        }
    }
    Ok(api_settings(State(hub), Query(HashMap::new())).await)
}

async fn api_provider(
    State(hub): State<Arc<HubState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let svc_id = body.get("service").and_then(Value::as_str).unwrap_or("");
    if let Some(preset) = session::find_service(svc_id) {
        let _ = session::save_setting("provider", json!(preset.provider));
        let _ = session::save_setting("api_base", json!(preset.api_base));
        if !preset.api_key_env.is_empty() {
            let _ = session::save_setting("api_key_env", json!(preset.api_key_env));
        }
        let _ = session::save_setting("model", json!(preset.default_model));
    }
    Ok(api_settings(State(hub), Query(HashMap::new())).await)
}

async fn api_logout(
    State(hub): State<Arc<HubState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let svc_id = body.get("service").and_then(Value::as_str).unwrap_or("");
    if svc_id == "chatgpt" {
        let _ = Store::default().logout_chatgpt().await;
    } else if let Some(preset) = session::find_service(svc_id) {
        if !preset.api_key_env.is_empty() {
            let _ = Store::default().set_api_key(preset.api_key_env, None);
        }
    }
    Ok(api_settings(State(hub), Query(HashMap::new())).await)
}

async fn api_post_mcp(
    State(hub): State<Arc<HubState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let name = body.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let mut s = session::load_settings();
    let servers = s
        .entry("mcp_servers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid mcp_servers" }))))?;
    if body.get("remove").and_then(Value::as_bool).unwrap_or(false) {
        servers.remove(&name);
    } else if let Some(url) = body.get("url").and_then(Value::as_str) {
        servers.insert(name, json!({ "url": url }));
    } else if let Some(argv) = body.get("argv").and_then(Value::as_array) {
        if let Some(cmd) = argv.first().and_then(Value::as_str) {
            servers.insert(name, json!({ "command": cmd, "args": &argv[1..] }));
        }
    }
    let _ = session::write_settings(&s);
    Ok(api_settings(State(hub), Query(HashMap::new())).await)
}

async fn api_mcp_tools(AxumPath(name): AxumPath<String>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let map = mcp::servers();
    let spec = map
        .get(&name)
        .ok_or_else(|| (StatusCode::NOT_FOUND, Json(json!({ "error": "No such MCP server" }))))?;
    let tools = mcp::list_tools_direct(spec)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.to_string() }))))?;
    Ok(Json(json!({ "tools": tools })))
}

async fn api_shutdown(State(hub): State<Arc<HubState>>) -> Json<Value> {
    hub.workbench.close_all();
    hub.shutdown.notify_waiters();
    Json(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn server_enforces_token_and_serves_embedded_ui() {
        let dir = tempdir().unwrap();
        let (addr, hub, handle) = start_server(dir.path().to_path_buf(), 0).await.unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Missing token on /api/ping is forbidden
        let unauth = client
            .get(format!("http://127.0.0.1:{}/api/ping", addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 403);

        // Authorized request succeeds
        let ok = client
            .get(format!("http://127.0.0.1:{}/api/ping", addr.port()))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status().as_u16(), 200);
        let body: Value = ok.json().await.unwrap();
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));

        // Root index serves HTML
        let page = client
            .get(format!("http://127.0.0.1:{}/?token={}", addr.port(), hub.token))
            .send()
            .await
            .unwrap();
        assert_eq!(page.status().as_u16(), 200);
        assert!(page.text().await.unwrap().contains("Freehand"));

        hub.shutdown.notify_waiters();
        let _ = handle.await;
    }
}
