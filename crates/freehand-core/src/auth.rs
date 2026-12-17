//! Authentication store (`auth.json` with Win32 file locking), OAuth PKCE ChatGPT flow, API key resolution,
//! HTTP client builder (honoring `SSL_CERT_FILE`), and Google Cloud ADC lookup.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::Rng;
use reqwest::{Certificate, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;
use uuid::Uuid;

use crate::win;

pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const AGENT_NAME: &str = "Freehand";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const CALLBACK_PATH: &str = "/auth/callback";
pub const DEFAULT_PORT: u16 = 1455;
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
pub const REFRESH_MARGIN_S: f64 = 300.0;
pub const USER_AGENT: &str = concat!("freehand/", env!("CARGO_PKG_VERSION"));

pub const TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("{0}")]
    Temporary(String),
    #[error("{0}")]
    NeedLogin(String),
}

pub fn auth_base() -> String {
    std::env::var("FREEHAND_AUTH_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://auth.openai.com".to_string())
        .trim_end_matches('/')
        .to_string()
}

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn random_urlsafe(len: usize) -> String {
    let mut buf = vec![0u8; len];
    rand::rng().fill_bytes(&mut buf);
    b64url(&buf)
}

/// Trusts every certificate in the PEM file at `path` (`SSL_CERT_FILE`). A file that cannot be used is an error: it
/// would otherwise show up later as a certificate problem of the service.
fn add_ca_file(builder: reqwest::ClientBuilder, path: &str) -> Result<reqwest::ClientBuilder, AuthError> {
    let path = path.trim();
    if path.is_empty() {
        return Ok(builder);
    }
    let bad = |why: String| AuthError::Temporary(format!("SSL_CERT_FILE={path} cannot be used: {why}"));
    let pem = fs::read(path).map_err(|e| bad(e.to_string()))?;
    let certs = Certificate::from_pem_bundle(&pem).map_err(|e| bad(e.to_string()))?;
    if certs.is_empty() {
        return Err(bad("it holds no PEM certificate".into()));
    }
    Ok(certs.into_iter().fold(builder, |b, c| b.add_root_certificate(c)))
}

/// Builds a `reqwest::Client` respecting `SSL_CERT_FILE` (for corporate/proxy CAs on Windows) and `USER_AGENT`.
pub fn build_http_client(timeout: Duration) -> Result<Client, AuthError> {
    build_http_client_with(timeout, reqwest::redirect::Policy::default())
}

pub fn build_http_client_with(timeout: Duration, redirects: reqwest::redirect::Policy) -> Result<Client, AuthError> {
    let builder = Client::builder()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .redirect(redirects)
        .connect_timeout(Duration::from_secs(30));
    add_ca_file(builder, &std::env::var("SSL_CERT_FILE").unwrap_or_default())?
        .build()
        .map_err(|e| AuthError::Temporary(format!("failed to build HTTP client: {e}")))
}

/// Returns a process-wide pooled `reqwest::Client` reusing TLS state and HTTP/2 connections.
/// Streaming callers bound idle stalls per frame with `tokio::time::timeout`.
pub fn shared_http_client() -> Result<Client, AuthError> {
    static POOL: OnceLock<Mutex<(String, Option<Client>)>> = OnceLock::new();
    let cur_ca = std::env::var("SSL_CERT_FILE").unwrap_or_default();
    let lock = POOL.get_or_init(|| Mutex::new((String::new(), None)));
    let mut guard = lock.lock().unwrap();
    if guard.0 == cur_ca {
        if let Some(c) = &guard.1 {
            return Ok(c.clone());
        }
    }
    let builder = Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30));
    let client = add_ca_file(builder, &cur_ca)?
        .build()
        .map_err(|e| AuthError::Temporary(format!("failed to build shared HTTP client: {e}")))?;
    guard.0 = cur_ca;
    guard.1 = Some(client.clone());
    Ok(client)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthData {
    #[serde(default)]
    pub active: Option<String>,
    #[serde(default)]
    pub accounts: HashMap<String, Value>,
    #[serde(default)]
    pub api_keys: HashMap<String, String>,
}

/// Locked credential store persisted in `$FREEHAND_HOME/auth.json`.
#[derive(Debug, Clone)]
pub struct Store {
    pub root: PathBuf,
    pub path: PathBuf,
}

impl Default for Store {
    fn default() -> Self {
        Self::new(win::home_dir())
    }
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        let path = root.join("auth.json");
        Self { root, path }
    }

    pub fn load(&self) -> AuthData {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return AuthData::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, data: &AuthData) -> Result<(), AuthError> {
        let val = serde_json::to_value(data)
            .map_err(|e| AuthError::Temporary(format!("serialize auth.json: {e}")))?;
        win::atomic_write_json(&self.path, &val)
            .map_err(|e| AuthError::Temporary(format!("write auth.json: {e}")))
    }

    fn lock(&self) -> Result<win::FileLock, AuthError> {
        win::FileLock::acquire(&self.root.join("auth.lock"), false)
            .map_err(|e| AuthError::Temporary(format!("acquire auth.lock: {e}")))
    }

    pub fn host_id(&self) -> Result<String, AuthError> {
        let p = self.root.join("host_id");
        if let Ok(existing) = fs::read_to_string(&p) {
            let trimmed = existing.trim();
            if trimmed.starts_with("urn:uuid:") {
                return Ok(trimmed.to_string());
            }
        }
        let id = format!("urn:uuid:{}", Uuid::new_v4());
        win::atomic_write(&p, format!("{id}\n").as_bytes())
            .map_err(|e| AuthError::Temporary(format!("write host_id: {e}")))?;
        Ok(id)
    }

    pub fn active(&self) -> Option<Value> {
        let data = self.load();
        data.active
            .as_deref()
            .and_then(|sub| data.accounts.get(sub).cloned())
    }

    pub fn has_login(&self) -> bool {
        let Some(acct) = self.active() else {
            return false;
        };
        acct.get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            && acct.get("plan_usage").and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn api_keys(&self) -> HashMap<String, String> {
        self.load()
            .api_keys
            .into_iter()
            .map(|(k, v)| (k, v.trim().to_string()))
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }

    pub fn resolve_api_key(&self, env_name: &str) -> Option<String> {
        if let Ok(v) = std::env::var(env_name) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        self.api_keys().get(env_name).cloned()
    }

    pub fn set_api_key(&self, name: &str, value: Option<&str>) -> Result<bool, AuthError> {
        let _guard = self.lock()?;
        let mut data = self.load();
        let changed = match value {
            None => data.api_keys.remove(name).is_some(),
            Some(v) => {
                // A pasted key often carries a trailing newline or space, which is not a valid header value.
                data.api_keys.insert(name.to_string(), v.trim().to_string());
                true
            }
        };
        if changed {
            self.save(&data)?;
        }
        Ok(changed)
    }

    /// Returns a valid ChatGPT access token, refreshing safely under `auth.lock` when within `REFRESH_MARGIN_S`.
    pub async fn access_token(&self, force_refresh: bool) -> Result<String, AuthError> {
        let acct = self
            .active()
            .filter(|a| a.get("refresh_token").and_then(Value::as_str).is_some())
            .ok_or_else(|| AuthError::NeedLogin("not signed in with ChatGPT; run `freehand login`".into()))?;
        let exp = acct.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
        if !force_refresh && exp - REFRESH_MARGIN_S > now_epoch() {
            if let Some(tok) = acct.get("access_token").and_then(Value::as_str) {
                return Ok(tok.to_string());
            }
        }

        let seen = acct
            .get("access_token")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let _guard = self.lock()?;
        let mut data = self.load();
        let sub = data.active.clone().ok_or_else(|| {
            AuthError::NeedLogin("not signed in with ChatGPT; run `freehand login`".into())
        })?;
        let acct = data.accounts.get(&sub).cloned().ok_or_else(|| {
            AuthError::NeedLogin("not signed in with ChatGPT; run `freehand login`".into())
        })?;
        let fresh = acct.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0) - REFRESH_MARGIN_S > now_epoch();
        if fresh && (!force_refresh || acct.get("access_token").and_then(Value::as_str) != seen.as_deref()) {
            if let Some(tok) = acct.get("access_token").and_then(Value::as_str) {
                return Ok(tok.to_string());
            }
        }

        let client_id = acct
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or(DYNAMIC_CLIENT_ID)
            .to_string();
        let refresh = acct
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if refresh.is_empty() {
            return Err(AuthError::NeedLogin(
                "not signed in with ChatGPT; run `freehand login`".into(),
            ));
        }

        let client = build_http_client(Duration::from_secs(60))?;
        let resp = client
            .post(format!("{}/api/accounts/oauth/token", auth_base()))
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id.as_str()),
                ("refresh_token", refresh.as_str()),
                ("resource", RESOURCE),
            ])
            .send()
            .await
            .map_err(|e| AuthError::Temporary(format!("token refresh failed: {e}")))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let code = error_code(&body);
            if let Some(c) = code.as_deref() {
                if TERMINAL_REFRESH_ERRORS.contains(&c) {
                    if let Some(entry) = data.accounts.get_mut(&sub).and_then(Value::as_object_mut) {
                        for k in ["access_token", "refresh_token", "id_token", "expires_at"] {
                            entry.remove(k);
                        }
                    }
                    let _ = self.save(&data);
                    return Err(AuthError::NeedLogin(format!(
                        "the ChatGPT sign-in is no longer valid ({c}); run `freehand login`"
                    )));
                }
            }
            return Err(AuthError::Temporary(format!(
                "token refresh failed (HTTP {}, {})",
                status.as_u16(),
                code.as_deref().unwrap_or("no error code")
            )));
        }

        let token_json: Value = serde_json::from_str(&body)
            .map_err(|e| AuthError::Temporary(format!("invalid token JSON: {e}")))?;
        let mut updated = acct;
        apply_token_response(&mut updated, &token_json)?;
        let access = updated
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        data.accounts.insert(sub, updated);
        self.save(&data)?;
        Ok(access)
    }

    /// Runs ChatGPT OAuth PKCE browser login with loopback callback listener on `127.0.0.1`.
    pub async fn login_chatgpt<F>(&self, new_account: bool, notify: F) -> Result<(Value, bool), AuthError>
    where
        F: Fn(&str),
    {
        let host_id = self.host_id()?;
        let existing = if new_account { None } else { self.active() };
        let existing_cid = existing
            .as_ref()
            .and_then(|a| a.get("client_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let client_id = existing_cid.clone().unwrap_or_else(|| DYNAMIC_CLIENT_ID.to_string());
        let reauth = existing_cid.is_some();

        let verifier = random_urlsafe(32);
        let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
        let state = random_urlsafe(32);
        let nonce = random_urlsafe(32);

        let listener = match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)).await {
            Ok(l) => l,
            Err(_) => TcpListener::bind(("127.0.0.1", 0))
                .await
                .map_err(|e| AuthError::Temporary(format!("callback bind failed: {e}")))?,
        };
        let port = listener
            .local_addr()
            .map_err(|e| AuthError::Temporary(format!("callback port: {e}")))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");

        let mut url = Url::parse(&format!("{}/api/accounts/authorize", auth_base()))
            .map_err(|e| AuthError::Temporary(format!("invalid auth URL: {e}")))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("client_id", &client_id);
            q.append_pair("response_type", "code");
            q.append_pair("redirect_uri", &redirect_uri);
            q.append_pair("scope", SCOPE);
            q.append_pair("resource", RESOURCE);
            q.append_pair("state", &state);
            q.append_pair("nonce", &nonce);
            q.append_pair("code_challenge", &challenge);
            q.append_pair("code_challenge_method", "S256");
            q.append_pair("ext_agent_host_id", &host_id);
            if reauth {
                if let Some(email) = existing.as_ref().and_then(|e| e.get("email")).and_then(Value::as_str) {
                    q.append_pair("login_hint", email);
                }
            } else {
                q.append_pair("agent_name_hint", AGENT_NAME);
            }
        }
        notify(url.as_str());

        let result = tokio::time::timeout(
            Duration::from_secs(600),
            wait_for_callback(listener, &state),
        )
        .await
        .map_err(|_| AuthError::Temporary("timed out waiting for the browser sign-in".into()))??;

        if let Some(err) = result.get("error") {
            return Err(AuthError::Temporary(format!(
                "ChatGPT sign-in was not completed ({err})"
            )));
        }
        let code = result
            .get("code")
            .cloned()
            .ok_or_else(|| AuthError::Temporary("missing authorization code".into()))?;
        let issued = if reauth {
            if let Some(cid) = result.get("client_id") {
                if cid != &client_id {
                    return Err(AuthError::Temporary(
                        "the callback returned a different client ID; not saved".into(),
                    ));
                }
            }
            client_id
        } else {
            let cid = result.get("client_id").cloned().unwrap_or_default();
            if cid.is_empty() || cid == DYNAMIC_CLIENT_ID {
                return Err(AuthError::Temporary(
                    "registration incomplete: callback did not contain an issued client ID".into(),
                ));
            }
            cid
        };

        let http = build_http_client(Duration::from_secs(60))?;
        let resp = http
            .post(format!("{}/api/accounts/oauth/token", auth_base()))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", issued.as_str()),
                ("code", code.as_str()),
                ("code_verifier", verifier.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("resource", RESOURCE),
            ])
            .send()
            .await
            .map_err(|e| AuthError::Temporary(format!("code exchange failed: {e}")))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(AuthError::Temporary(format!(
                "code exchange failed (HTTP {}, {})",
                status.as_u16(),
                error_code(&body).unwrap_or_else(|| "unknown".into())
            )));
        }

        let token_json: Value = serde_json::from_str(&body)
            .map_err(|e| AuthError::Temporary(format!("invalid token payload: {e}")))?;
        let id_tok = token_json
            .get("id_token")
            .and_then(Value::as_str)
            .ok_or_else(|| AuthError::Temporary("token response did not contain an ID token".into()))?;
        let claims = check_id_token(id_tok, &issued, &nonce)?;
        let sub = claims
            .get("sub")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if reauth {
            if let Some(prev_sub) = existing.as_ref().and_then(|e| e.get("subject")).and_then(Value::as_str) {
                if prev_sub != sub {
                    return Err(AuthError::Temporary(
                        "signed in as a different account; use `--new-account` to add it".into(),
                    ));
                }
            }
        }

        let _guard = self.lock()?;
        let mut data = self.load();
        let mut acct = data.accounts.get(&sub).cloned().unwrap_or_else(|| json!({}));
        let first = acct.get("client_id").is_none();
        if let Some(obj) = acct.as_object_mut() {
            obj.insert("subject".into(), json!(sub));
            if let Some(em) = claims.get("email") {
                obj.insert("email".into(), em.clone());
            }
            if let Some(iss) = claims.get("iss") {
                obj.insert("issuer".into(), iss.clone());
            }
            obj.insert("client_id".into(), json!(issued));
            obj.insert("ext_agent_host_id".into(), json!(host_id));
        }
        apply_token_response(&mut acct, &token_json)?;
        data.accounts.insert(sub.clone(), acct.clone());
        data.active = Some(sub);
        self.save(&data)?;
        Ok((acct, first))
    }

    pub async fn logout_chatgpt(&self) -> Result<bool, AuthError> {
        let _guard = self.lock()?;
        let mut data = self.load();
        let Some(sub) = data.active.clone() else {
            return Ok(true);
        };
        let Some(mut acct) = data.accounts.get(&sub).cloned() else {
            return Ok(true);
        };
        let Some(refresh) = acct
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
        else {
            return Ok(true);
        };
        let cid = acct
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or(DYNAMIC_CLIENT_ID)
            .to_string();

        let mut revoked = false;
        if let Ok(http) = build_http_client(Duration::from_secs(20)) {
            if let Ok(resp) = http
                .get(format!("{}/.well-known/openid-configuration", auth_base()))
                .send()
                .await
            {
                if let Ok(meta) = resp.json::<Value>().await {
                    if let Some(endpoint) = meta.get("revocation_endpoint").and_then(Value::as_str) {
                        if let Ok(rev) = http
                            .post(endpoint)
                            .form(&[
                                ("token", refresh.as_str()),
                                ("token_type_hint", "refresh_token"),
                                ("client_id", cid.as_str()),
                            ])
                            .send()
                            .await
                        {
                            if rev.status().is_success() {
                                revoked = true;
                            }
                        }
                    }
                }
            }
        }
        if let Some(obj) = acct.as_object_mut() {
            for k in ["access_token", "refresh_token", "id_token", "expires_at"] {
                obj.remove(k);
            }
        }
        data.accounts.insert(sub, acct);
        self.save(&data)?;
        Ok(revoked)
    }
}

async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<HashMap<String, String>, AuthError> {
    loop {
        let (mut sock, _) = listener
            .accept()
            .await
            .map_err(|e| AuthError::Temporary(format!("callback accept: {e}")))?;
        let mut buf = vec![0u8; 8192];
        let n = match tokio::time::timeout(Duration::from_secs(3), sock.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            _ => continue,
        };
        if n == 0 {
            // Browser speculative preconnect socket closed with no HTTP request; keep listening
            continue;
        }
        let req_text = String::from_utf8_lossy(&buf[..n]);
        let first_line = req_text.lines().next().unwrap_or("");
        let target = first_line.split_whitespace().nth(1).unwrap_or("/");
        let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
            continue;
        };
        if parsed.path() != CALLBACK_PATH {
            let _ = write_http_html(&mut sock, 404, "Not found.").await;
            continue;
        }
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        if params.get("state").map(String::as_str) != Some(expected_state) {
            let _ = write_http_html(
                &mut sock,
                400,
                "This sign-in link does not match the pending Freehand sign-in.",
            )
            .await;
            continue;
        }
        if params.contains_key("error") {
            let _ = write_http_html(
                &mut sock,
                400,
                "ChatGPT was not connected. You can close this window.",
            )
            .await;
        } else if !params.contains_key("code") {
            let _ = write_http_html(
                &mut sock,
                400,
                "The callback did not contain an authorization code.",
            )
            .await;
        } else {
            let _ = write_http_html(
                &mut sock,
                200,
                "Signed in. You can close this window and return to the terminal.",
            )
            .await;
        }
        return Ok(params);
    }
}

async fn write_http_html(sock: &mut tokio::net::TcpStream, status: u16, msg: &str) -> std::io::Result<()> {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Freehand</title><body style='font-family:system-ui;padding:3em'><p>{msg}</p></body>"
    );
    let reason = if status == 200 { "OK" } else { "Error" };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(header.as_bytes()).await?;
    sock.write_all(body.as_bytes()).await?;
    sock.flush().await
}

pub fn jwt_claims(token: &str) -> Result<Value, AuthError> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| AuthError::Temporary("malformed ID token".into()))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| AuthError::Temporary(format!("malformed ID token ({e})")))?;
    serde_json::from_slice(&bytes).map_err(|e| AuthError::Temporary(format!("malformed ID token ({e})")))
}

pub fn check_id_token(id_token: &str, client_id: &str, nonce: &str) -> Result<Value, AuthError> {
    let claims = jwt_claims(id_token)?;
    if claims.get("iss").and_then(Value::as_str) != Some(auth_base().as_str()) {
        return Err(AuthError::Temporary("ID token issuer does not match".into()));
    }
    let aud_ok = match claims.get("aud") {
        Some(Value::String(s)) => s == client_id,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(client_id)),
        _ => false,
    };
    if !aud_ok {
        return Err(AuthError::Temporary(
            "ID token audience does not match the issued client ID".into(),
        ));
    }
    if claims.get("exp").and_then(Value::as_f64).unwrap_or(0.0) < now_epoch() - 60.0 {
        return Err(AuthError::Temporary("ID token has expired".into()));
    }
    if claims.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return Err(AuthError::Temporary(
            "ID token nonce does not match this sign-in".into(),
        ));
    }
    if claims.get("sub").and_then(Value::as_str).unwrap_or("").is_empty() {
        return Err(AuthError::Temporary("ID token has no subject".into()));
    }
    Ok(claims)
}

fn apply_token_response(acct: &mut Value, token: &Value) -> Result<(), AuthError> {
    let access = token
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError::Temporary("token response is missing access_token".into()))?;
    let refresh = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError::Temporary("token response is missing refresh_token".into()))?;
    let expires_in = token
        .get("expires_in")
        .and_then(Value::as_f64)
        .ok_or_else(|| AuthError::Temporary("token response is missing expires_in".into()))?;

    let scopes: Vec<String> = token
        .get("scope")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().map(ToOwned::to_owned).collect())
        .or_else(|| {
            acct.get("scopes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(ToOwned::to_owned)).collect())
        })
        .unwrap_or_default();
    let plan_usage = scopes.iter().any(|s| s == PLAN_SCOPE);

    let obj = acct
        .as_object_mut()
        .ok_or_else(|| AuthError::Temporary("account entry must be object".into()))?;
    obj.insert("access_token".into(), json!(access));
    obj.insert("refresh_token".into(), json!(refresh));
    obj.insert(
        "token_type".into(),
        json!(token.get("token_type").and_then(Value::as_str).unwrap_or("Bearer")),
    );
    obj.insert("expires_at".into(), json!(now_epoch() + expires_in));
    obj.insert("scopes".into(), json!(scopes));
    obj.insert("plan_usage".into(), json!(plan_usage));
    obj.insert(
        "saved_at".into(),
        json!(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
    );
    if let Some(id) = token.get("id_token").and_then(Value::as_str) {
        obj.insert("id_token".into(), json!(id));
    }
    Ok(())
}

pub fn error_code(body: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;
    if let Some(err) = obj.get("error") {
        if let Some(eo) = err.as_object() {
            return eo
                .get("code")
                .filter(|c| !c.is_null())
                .or_else(|| eo.get("type"))
                .and_then(code_text);
        }
        if let Some(s) = err.as_str() {
            return Some(s.to_string());
        }
    }
    obj.get("code").and_then(code_text)
}

/// An error code is usually a string, but some gateways send a number (`"code": 429`).
fn code_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Checks for Windows gcloud Application Default Credentials (`%APPDATA%\gcloud\application_default_credentials.json`).
pub fn google_credentials_file() -> Option<PathBuf> {
    if let Ok(named) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        let trimmed = named.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return p.is_file().then_some(p);
        }
    }
    let base = std::env::var("APPDATA")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::config_dir)?;
    let p = base.join("gcloud").join("application_default_credentials.json");
    p.is_file().then_some(p)
}

static GOOGLE_TOKEN_CACHE: OnceLock<Mutex<Option<(String, f64)>>> = OnceLock::new();

/// Obtains a Google Cloud OAuth access token for Vertex AI (`auth == "google"`).
/// Supports direct `access_token`, ADC `authorized_user` refresh token exchange via `oauth2.googleapis.com`,
/// and `gcloud auth application-default print-access-token` as a fallback.
pub async fn google_access_token(force_refresh: bool) -> Result<String, AuthError> {
    if !force_refresh {
        if let Some((tok, exp)) = GOOGLE_TOKEN_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap()
            .clone()
        {
            if exp - 60.0 > now_epoch() {
                return Ok(tok);
            }
        }
    }

    if let Some(p) = google_credentials_file() {
        let raw = fs::read_to_string(&p).map_err(|e| AuthError::Temporary(e.to_string()))?;
        let val: Value = serde_json::from_str(&raw).map_err(|e| AuthError::Temporary(e.to_string()))?;
        if let Some(tok) = val.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            *GOOGLE_TOKEN_CACHE.get_or_init(|| Mutex::new(None)).lock().unwrap() =
                Some((tok.to_string(), now_epoch() + 3000.0));
            return Ok(tok.to_string());
        }
        if let (Some(cid), Some(csec), Some(rtok)) = (
            val.get("client_id").and_then(Value::as_str),
            val.get("client_secret").and_then(Value::as_str),
            val.get("refresh_token").and_then(Value::as_str),
        ) {
            let client = build_http_client(Duration::from_secs(30))?;
            let resp = client
                .post("https://oauth2.googleapis.com/token")
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", cid),
                    ("client_secret", csec),
                    ("refresh_token", rtok),
                ])
                .send()
                .await
                .map_err(|e| AuthError::Temporary(format!("Google token refresh failed: {e}")))?;
            let body = resp.text().await.unwrap_or_default();
            if let Ok(parsed) = serde_json::from_str::<Value>(&body) {
                if let Some(tok) = parsed.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    let ttl = parsed.get("expires_in").and_then(Value::as_f64).unwrap_or(3500.0);
                    *GOOGLE_TOKEN_CACHE.get_or_init(|| Mutex::new(None)).lock().unwrap() =
                        Some((tok.to_string(), now_epoch() + ttl));
                    return Ok(tok.to_string());
                }
            }
            return Err(AuthError::NeedLogin(
                "The Google Cloud ADC token could not be refreshed; run `gcloud auth application-default login`."
                    .into(),
            ));
        }
    }

    // Fallback to `gcloud auth application-default print-access-token` for GCE / Workload Identity / non-JSON setups
    let res = tokio::task::spawn_blocking(|| {
        use std::os::windows::process::CommandExt;
        // The Cloud SDK installs a batch file, which Windows does not find under the bare name.
        std::process::Command::new("gcloud.cmd")
            .args(["auth", "application-default", "print-access-token"])
            .creation_flags(0x0800_0000)
            .output()
    })
    .await
    .map_err(|e| AuthError::Temporary(e.to_string()))?;

    if let Ok(out) = res {
        if out.status.success() {
            let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !tok.is_empty() {
                *GOOGLE_TOKEN_CACHE.get_or_init(|| Mutex::new(None)).lock().unwrap() =
                    Some((tok.clone(), now_epoch() + 3000.0));
                return Ok(tok);
            }
        }
    }
    Err(AuthError::NeedLogin(
        "No Google Cloud credentials; run `gcloud auth application-default login`".into(),
    ))
}

/// Discovers available models from an OpenAI/compatible `/models` endpoint (supports both ChatGPT plan & standard formats).
pub async fn list_models(token: Option<&str>, api_base: &str) -> Result<Vec<(String, String)>, AuthError> {
    let client = build_http_client(Duration::from_secs(15))?;
    let url = format!("{}/models", api_base.trim_end_matches('/'));
    let mut req = client.get(&url).header("Accept", "application/json");
    if let Some(tok) = token.filter(|s| !s.is_empty()) {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| AuthError::Temporary(format!("model discovery failed: {e}")))?;
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        return Err(AuthError::Temporary(format!("HTTP {st}: {body}")));
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|e| AuthError::Temporary(format!("invalid models JSON: {e}")))?;
    if let Some(models) = data.get("models").and_then(Value::as_array) {
        return Ok(models
            .iter()
            .filter(|m| m.get("visibility").and_then(Value::as_str).unwrap_or("list") == "list")
            .filter_map(|m| {
                let slug = m.get("slug").and_then(Value::as_str)?.to_string();
                let name = m
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(&slug)
                    .to_string();
                Some((slug, name))
            })
            .collect());
    }
    Ok(data
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?.to_string();
                    Some((id.clone(), id))
                })
                .collect()
        })
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unusable_ca_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("ca.pem");
        fs::write(&empty, "not a certificate").unwrap();
        assert!(add_ca_file(Client::builder(), "").is_ok());
        assert!(add_ca_file(Client::builder(), &empty.to_string_lossy()).is_err());
        assert!(add_ca_file(Client::builder(), "C:/no/such/ca.pem").is_err());
    }
    use tempfile::tempdir;

    #[test]
    fn store_api_key_roundtrip_under_win_lock() {
        let dir = tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        assert!(store.set_api_key("OPENAI_API_KEY", Some("sk-test-123")).unwrap());
        assert_eq!(store.api_keys().get("OPENAI_API_KEY").map(String::as_str), Some("sk-test-123"));
        assert!(store.set_api_key("OPENAI_API_KEY", None).unwrap());
        assert!(!store.api_keys().contains_key("OPENAI_API_KEY"));
    }

    #[test]
    fn error_code_extracts_nested_and_flat_errors() {
        assert_eq!(error_code(r#"{"error":{"code":"invalid_grant"}}"#).as_deref(), Some("invalid_grant"));
        assert_eq!(error_code(r#"{"error":"access_denied"}"#).as_deref(), Some("access_denied"));
    }

    #[test]
    fn error_code_accepts_a_numeric_code() {
        assert_eq!(error_code(r#"{"error":{"code":429,"message":"slow down"}}"#).as_deref(), Some("429"));
        assert_eq!(error_code(r#"{"error":{"code":"rate_limit_exceeded"}}"#).as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(error_code(r#"{"code":503}"#).as_deref(), Some("503"));
        assert_eq!(
            error_code(r#"{"error":{"code":null,"type":"overloaded_error"}}"#).as_deref(),
            Some("overloaded_error")
        );
    }

    #[test]
    fn a_stored_api_key_is_trimmed() {
        let dir = tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        assert!(store.set_api_key("OPENAI_API_KEY", Some("sk-test-123\r\n")).unwrap());
        assert_eq!(store.api_keys().get("OPENAI_API_KEY").map(String::as_str), Some("sk-test-123"));
    }
}
