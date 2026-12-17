//! Core ReAct `Agent` loop, pricing table, tool specs, `transcript.json` self-edit handling, compaction, retries, and meter.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rand::RngExt;
use regex::Regex;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Notify};
use url::Url;
use uuid::Uuid;

use crate::auth::{self, AuthError, Store};
use crate::calltrace::Trace;
use crate::compaction::{self, CompactionConfig};
use crate::progress::Reminder;
use crate::providers::{self, CallParams, NormalizedResponse, ProviderError, ProviderKind, StreamCallback, StreamSignal};
use crate::shellenv::{self, ShellEnvironmentPolicy};
use crate::win::{self, FileLock, ResolvedShell};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LONG_CONTEXT_ABOVE: u64 = 272_000;
pub const PROMPT_MD: &str = include_str!("../../../assets/prompt.md");
pub const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";
pub const RETRY_DELAY_S: f64 = 0.2;
pub const CONNECTION_RETRY_DELAY_S: f64 = 5.0;
pub const LOCAL_REFUSED_TRIES: u32 = 3;
pub const IMAGE_TOKENS_EST: i64 = 1500;
pub const VIEW_LABEL_CHARS: usize = 400;

pub const NON_RETRYABLE_CODES: &[&str] = &[
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
    "insufficient_quota",
    "quota_exceeded",
    "usage_limit_reached",
    "billing_hard_limit_reached",
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "context_length_exceeded",
    "model_not_found",
    "content_policy_violation",
];

pub const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

#[derive(Debug, Clone, Copy)]
pub struct TokenRates {
    pub input: f64,
    pub cached_input: f64,
    pub cache_write: f64,
    pub output: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct ModelPricing {
    pub standard: TokenRates,
    pub long: Option<TokenRates>,
    pub long_above: u64,
}

const fn per_m(inp: f64, cached: f64, write: f64, out: f64) -> TokenRates {
    TokenRates {
        input: inp / 1_000_000.0,
        cached_input: cached / 1_000_000.0,
        cache_write: write / 1_000_000.0,
        output: out / 1_000_000.0,
    }
}

pub fn lookup_pricing(model: &str) -> Option<ModelPricing> {
    let bm = base_model(model);
    let p = |inp, c, w, o| {
        Some(ModelPricing {
            standard: per_m(inp, c, w, o),
            long: None,
            long_above: LONG_CONTEXT_ABOVE,
        })
    };
    let pl = |inp, c, w, o, li, lc, lw, lo, thr| {
        Some(ModelPricing {
            standard: per_m(inp, c, w, o),
            long: Some(per_m(li, lc, lw, lo)),
            long_above: thr,
        })
    };
    let builtin = match bm.as_str() {
        "gpt-6.2-astra" => pl(8.0, 0.40, 10.0, 40.0, 16.0, 0.80, 20.0, 60.0, LONG_CONTEXT_ABOVE),
        "gpt-6.2-sol" | "gpt-6.1-sol" => pl(2.0, 0.10, 2.50, 10.0, 4.0, 0.20, 5.0, 15.0, LONG_CONTEXT_ABOVE),
        "gpt-6.1-terra" => pl(1.0, 0.05, 1.25, 5.0, 2.0, 0.10, 2.50, 7.50, LONG_CONTEXT_ABOVE),
        "gpt-6-astra" => pl(10.0, 1.0, 12.50, 50.0, 20.0, 2.0, 25.0, 75.0, LONG_CONTEXT_ABOVE),
        "gpt-6-sol" => pl(2.0, 0.20, 2.50, 10.0, 4.0, 0.40, 5.0, 15.0, LONG_CONTEXT_ABOVE),
        "gpt-6-luna" => pl(0.10, 0.01, 0.125, 0.50, 0.20, 0.02, 0.25, 0.75, LONG_CONTEXT_ABOVE),
        "gpt-5.6-sol" => pl(4.0, 0.40, 5.0, 20.0, 8.0, 0.80, 10.0, 30.0, LONG_CONTEXT_ABOVE),
        "gpt-5.6-terra" => pl(2.0, 0.20, 2.50, 12.0, 4.0, 0.40, 5.0, 18.0, LONG_CONTEXT_ABOVE),
        "gpt-5.6-luna" => pl(0.20, 0.02, 0.25, 1.20, 0.40, 0.04, 0.50, 1.80, LONG_CONTEXT_ABOVE),
        "claude-fable-5-2" => p(8.0, 0.20, 10.0, 40.0),
        "claude-fable-5-1" => p(10.0, 0.25, 12.50, 50.0),
        "claude-fable-5" => p(10.0, 1.0, 12.50, 50.0),
        "claude-opus-5-5" => p(4.0, 0.20, 5.0, 20.0),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" | "claude-opus-4-5" => {
            p(5.0, 0.50, 6.25, 25.0)
        }
        "claude-sonnet-5-5" | "claude-sonnet-5" => p(2.0, 0.20, 2.50, 10.0),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" => p(3.0, 0.30, 3.75, 15.0),
        "claude-haiku-5-5" => pl(0.10, 0.01, 0.125, 0.50, 0.50, 0.05, 0.625, 2.50, 100_000),
        "claude-haiku-4-5" => p(1.0, 0.10, 1.25, 5.0),
        "gemini-4-neon" => p(3.0, 0.15, 3.0, 15.0),
        "gemini-4-hydrogen" => p(1.5, 0.075, 1.5, 7.5),
        "gemini-4-carbon" | "gemini-4-argon" => p(2.0, 0.10, 2.0, 10.0),
        "gemini-2.5-pro" => pl(1.25, 0.125, 1.25, 10.0, 2.50, 0.25, 2.50, 15.0, 200_000),
        "gemini-2.5-flash" => p(0.30, 0.03, 0.30, 2.50),
        "gemini-2.5-flash-lite" => p(0.10, 0.01, 0.10, 0.40),
        "deepseek-v4-pro" => p(0.66, 0.022, 0.66, 1.98),
        "deepseek-v4.1-flash" | "deepseek-v4-flash" => p(0.15, 0.003, 0.15, 0.60),
        "deepseek-chat" | "deepseek-reasoner" => p(0.28, 0.028, 0.28, 0.42),
        "kimi-k3.1-pro" => p(2.0, 0.20, 2.0, 10.0),
        "kimi-k3" => p(2.0, 0.20, 3.0, 10.0),
        "kimi-k2.7-code" => p(0.60, 0.10, 0.60, 3.50),
        "kimi-k2.6" => p(0.60, 0.10, 0.60, 3.00),
        "qwen3.8-max" => p(2.0, 0.25, 2.50, 6.0),
        "qwen3.8-flash" => p(0.15, 0.016, 0.20, 0.47),
        "glm-5.3" => p(1.40, 0.26, 1.40, 4.40),
        "glm-5" => p(1.0, 0.20, 1.0, 3.20),
        "glm-4.7" => p(0.60, 0.11, 0.60, 2.20),
        "minimax-m3" => pl(0.30, 0.06, 0.30, 1.20, 0.60, 0.12, 0.60, 2.40, 512_000),
        "minimax-m3.1-flash" => p(0.15, 0.015, 0.15, 0.60),
        "mistral-large-4" => p(0.70, 0.07, 0.70, 2.10),
        "gpt-oss-120b" => p(0.15, 0.075, 0.15, 0.60),
        "grok-4.7" => pl(2.0, 0.50, 2.0, 6.0, 4.0, 1.0, 4.0, 12.0, 200_000),
        "grok-4" => p(3.0, 0.75, 3.0, 15.0),
        _ => None,
    };
    builtin.or_else(|| cached_pricing(model))
}

pub fn cached_pricing(model: &str) -> Option<ModelPricing> {
    let raw = fs::read_to_string(win::home_dir().join("models.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let models = val.get("models")?.as_object()?;
    let bm = base_model(model);
    let bml = bm.to_ascii_lowercase();
    for key in [model, bm.as_str(), bml.as_str()] {
        if let Some(pr) = models.get(key).and_then(|e| e.get("pricing")).and_then(Value::as_object) {
            let inp = pr.get("input").and_then(Value::as_f64).unwrap_or(0.0);
            let cached = pr.get("cached_input").and_then(Value::as_f64).unwrap_or(0.0);
            let cw = pr.get("cache_write").and_then(Value::as_f64).unwrap_or(inp);
            let out = pr.get("output").and_then(Value::as_f64).unwrap_or(0.0);
            return Some(ModelPricing {
                standard: TokenRates {
                    input: inp,
                    cached_input: cached,
                    cache_write: cw,
                    output: out,
                },
                long: None,
                long_above: LONG_CONTEXT_ABOVE,
            });
        }
    }
    None
}

/// Computes USD cost from `(input, cached, output)` token counts using built-in + synced pricing.
pub fn cost_for_tokens(model: &str, inp: u64, cached: u64, out_t: u64) -> (f64, bool) {
    let Some(mp) = lookup_pricing(model) else {
        return (0.0, false);
    };
    let rates = mp
        .long
        .filter(|_| inp > mp.long_above)
        .unwrap_or(mp.standard);
    let uncached = inp.saturating_sub(cached) as f64;
    let cost = uncached * rates.input + (cached as f64) * rates.cached_input + (out_t as f64) * rates.output;
    (cost, true)
}

pub fn base_model(model: &str) -> String {
    let before_at = model.split('@').next().unwrap_or(model);
    let slug = before_at.rsplit('/').next().unwrap_or(before_at).split(':').next().unwrap_or("");
    let low = slug.to_ascii_lowercase();
    for fam in ["claude-", "gemini-", "deepseek-", "kimi-", "qwen", "glm-", "minimax-", "grok-", "gpt-"] {
        if let Some(i) = low.find(fam) {
            return low[i..].to_string();
        }
    }
    low
}

/// The single tool definition exposed to the model (matching upstream `runtime/agent.py` verbatim).
pub fn tool_specs(user: &str) -> Vec<Value> {
    vec![json!({
        "type": "function",
        "name": "bash",
        "description": format!(
            "Run a bash command (bash -lc) as {user} in the workdir from config.json. Returns combined stdout+stderr and the \
exit code; the process group is killed after timeout_s seconds (default from config.json). For a job that \
should keep running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "timeout_s": { "type": "integer", "description": "seconds before the command is killed" },
                "description": {
                    "type": "string",
                    "description": "Required: a clear, concise description of what this command does, in active voice and in the \
person's language. Never use words like 'complex' or 'risk'; just describe what it does. \
Use plain words, not internal reasoning. Do not echo the command's text, flags or file paths: \
the person often reads this description without seeing the command. \
For simple commands (git, npm, standard CLI tools), keep it brief (about 5–10 English words, \
or similarly concise in the person's language): \
ls → 'List files in current directory'; git status → 'Show working tree status'; \
npm install → 'Install package dependencies'. \
For commands harder to parse at a glance (pipes, obscure flags, etc.), add enough context to \
clarify what they do: find . -name '*.tmp' -delete → 'Find and delete temporary files recursively'; \
git reset --hard origin/main → 'Discard all local changes and match remote main'; \
curl -s url | jq '.data[]' → 'Fetch JSON from URL and extract data array elements'."
                }
            },
            "required": ["command", "description"],
            "additionalProperties": false
        }
    })]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub model: String,
    pub api_base: String,
    pub provider: String,
    /// The variable that holds the key, if the person named one. Read it through `key_env()`.
    pub api_key_env: Option<String>,
    pub auth: String,
    pub stream: bool,
    pub prompt_cache_key: bool,
    pub reasoning_effort: String,
    pub reasoning_summary: Option<String>,
    pub service_tier: Option<String>,
    pub progress_updates: bool,
    pub max_output_tokens: Option<u64>,
    pub parallel_tool_calls: bool,
    pub keep_reasoning_items: bool,
    #[serde(default)]
    pub compaction: CompactionConfig,
    pub workdir: String,
    pub bash_timeout_s: u64,
    pub tool_output_max_chars: usize,
    pub image_max_bytes: usize,
    pub status_line: bool,
    pub max_turns: Option<u64>,
    pub max_cost_usd: Option<f64>,
    pub pricing_per_token: Option<Value>,
    pub context_window: Option<u64>,
    pub shell_environment_policy: Option<ShellEnvironmentPolicy>,
    pub send_reasoning: Option<Value>,
    pub request_extra: Option<Value>,
    pub accounts: Option<Value>,
    pub retry_budget_s: Option<f64>,
    pub request_max_retries: u32,
    pub stream_max_retries: u32,
    #[serde(default = "default_true")]
    pub unbounded_connection_retries: bool,
    pub stream_idle_timeout_ms: u64,
    /// Anthropic: while a command runs, refresh the prompt cache this many seconds after the last request.
    pub cache_keepalive_s: Option<f64>,
    pub cache_keepalive_max: Option<u64>,
    pub gateway: Option<Value>,
    pub connection_id: Option<String>,
    pub project_instructions: Option<bool>,
    #[serde(default = "default_mid_turn")]
    pub mid_turn_steering: Value,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

fn default_true() -> bool {
    true
}

fn default_mid_turn() -> Value {
    json!("auto")
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: "gpt-6-astra".into(),
            api_base: "https://api.openai.com/v1".into(),
            provider: providers::RESPONSES.into(),
            api_key_env: None,
            auth: "auto".into(),
            stream: true,
            prompt_cache_key: true,
            reasoning_effort: "high".into(),
            reasoning_summary: None,
            service_tier: None,
            progress_updates: false,
            max_output_tokens: None,
            parallel_tool_calls: true,
            keep_reasoning_items: true,
            compaction: CompactionConfig::default(),
            workdir: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".into()),
            bash_timeout_s: 120,
            tool_output_max_chars: 40_000,
            image_max_bytes: 4_000_000,
            status_line: true,
            max_turns: Some(1000),
            max_cost_usd: None,
            pricing_per_token: None,
            context_window: None,
            shell_environment_policy: None,
            send_reasoning: Some(json!("auto")),
            request_extra: None,
            accounts: None,
            retry_budget_s: None,
            request_max_retries: 4,
            stream_max_retries: 5,
            unbounded_connection_retries: true,
            stream_idle_timeout_ms: 300_000,
            cache_keepalive_s: Some(240.0),
            cache_keepalive_max: None,
            gateway: None,
            connection_id: None,
            project_instructions: None,
            mid_turn_steering: json!("auto"),
            extra: HashMap::new(),
        }
    }
}

impl AgentConfig {
    /// The variable that holds this config's API key. One the person named is used as named. The provider's own
    /// (OPENAI_API_KEY, ANTHROPIC_API_KEY) stands in only at the provider's own address: that key belongs to that
    /// service, and no other address may receive it.
    pub fn key_env(&self) -> Option<&str> {
        if let Some(named) = self.api_key_env.as_deref().filter(|s| !s.is_empty()) {
            return Some(named);
        }
        let prov = ProviderKind::from_name(&self.provider);
        let base = self.api_base.trim_end_matches('/');
        let own = !prov.default_key_env().is_empty() && (base.is_empty() || base == prov.default_api_base());
        own.then(|| prov.default_key_env())
    }

    /// Whether the ChatGPT sign-in signs this config's calls: only at OpenAI's own address, and not when the person
    /// named another key that is set.
    pub fn plan_signs(&self, store: &Store) -> bool {
        match self.auth.as_str() {
            "chatgpt" => return true,
            "auto" => {}
            _ => return false,
        }
        let prov = ProviderKind::from_name(&self.provider);
        let named = self.api_key_env.as_deref().filter(|e| !e.is_empty() && *e != prov.default_key_env());
        prov == ProviderKind::Responses
            && self.api_base.trim_end_matches('/') == prov.default_api_base()
            && named.is_none_or(|e| store.resolve_api_key(e).is_none())
            && store.has_login()
    }

    /// The token that signs this config's calls, and what kind it is ("none" when there is none).
    pub async fn credential(&self, store: &Store, force_refresh: bool) -> Result<(Option<String>, String), AuthError> {
        if self.auth == "none" {
            return Ok((None, "none".into()));
        }
        if self.auth == "google" {
            return Ok((Some(auth::google_access_token(force_refresh).await?), "google".into()));
        }
        if self.plan_signs(store) {
            return Ok((Some(store.access_token(force_refresh).await?), "chatgpt".into()));
        }
        if let Some(tok) = self.key_env().and_then(|env| store.resolve_api_key(env)) {
            return Ok((Some(tok), "api_key".into()));
        }
        if self.auth == "auto" {
            return Ok((None, "none".into()));
        }
        Err(AuthError::NeedLogin(format!(
            "missing credential for {} (set {} or use `/login` / `freehand login`)",
            self.provider,
            self.key_env().unwrap_or("--api-key-env")
        )))
    }

    /// Reads a session's `config.json`. A missing or null setting takes its default; a wrong one is an error, because
    /// running with default settings would silently change the model and the address.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let mut val: Value = serde_json::from_str(text).map_err(|e| format!("not valid JSON ({e})"))?;
        let defaults = serde_json::to_value(Self::default()).unwrap_or_default();
        let obj = val.as_object_mut().ok_or("not a JSON object")?;
        // For these two, null means "off" where the default is a number.
        obj.retain(|k, v| {
            !v.is_null() || matches!(k.as_str(), "max_turns" | "cache_keepalive_s") || defaults[k.as_str()].is_null()
        });
        serde_json::from_value(val).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session_id: String,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub t0: f64,
    #[serde(default)]
    pub elapsed_s: f64,
    #[serde(default)]
    pub model_calls: u64,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub bash_calls: u64,
    #[serde(default)]
    pub transcript_edits: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub last_context_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default = "default_true")]
    pub cost_known: bool,
    #[serde(default)]
    pub model_latency_s: f64,
    #[serde(default)]
    pub throttle_waits: u64,
    #[serde(default)]
    pub throttle_wait_s: f64,
    #[serde(default)]
    pub crashes: u64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub finish_summary: Option<String>,
    #[serde(default)]
    pub auth: String,
    #[serde(default)]
    pub transcript_sha: String,
    #[serde(default)]
    pub transcript_edit_pending: bool,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub compaction_usage: Option<Value>,
}

impl Default for SessionMeta {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            turn: 0,
            t0: auth::now_epoch(),
            elapsed_s: 0.0,
            model_calls: 0,
            tool_calls: 0,
            bash_calls: 0,
            transcript_edits: 0,
            input_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            last_context_tokens: 0,
            cost_usd: 0.0,
            cost_known: true,
            model_latency_s: 0.0,
            throttle_waits: 0,
            throttle_wait_s: 0.0,
            crashes: 0,
            status: "idle".into(),
            summary: String::new(),
            finish_summary: None,
            auth: String::new(),
            transcript_sha: String::new(),
            transcript_edit_pending: false,
            started_at: None,
            compaction_usage: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewedImageInfo {
    pub kb: u64,
    pub w: Option<u32>,
    pub h: Option<u32>,
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    ModelCall { turn: u64, model: String },
    Stream(StreamSignal),
    Retry { attempt: u32, max: u32, wait_s: f64, reason: String },
    ToolStart { call_id: String, name: String, args: Value, output_path: String },
    ToolEnd { call_id: String, name: String, args: Value, result: String },
    CompactionStart { tokens_before: u64, reason: String },
    Compaction { tokens_before: u64, estimated_after: u64, error: Option<String>, fallback: bool },
    TranscriptEdit {
        when: String,
        before: usize,
        after: usize,
        tokens_before: Option<u64>,
        tokens_after_est: Option<u64>,
        images_before: usize,
        images_after: usize,
    },
    ViewedImages {
        viewed: Vec<ViewedImageInfo>,
        tokens_before: Option<u64>,
        tokens_after_est: Option<u64>,
    },
    Delivered { text: String, steered: bool },
    TurnEnd { status: String, summary: String },
}

pub type PreBashHook = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub type PostBashHook = Arc<dyn Fn(&str, i32, f64) + Send + Sync>;
pub type PostTurnHook = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub type QueuedInbox = Arc<Mutex<VecDeque<(String, Vec<(String, Vec<u8>)>)>>>;

pub struct Agent {
    pub dir: PathBuf,
    pub cfg: AgentConfig,
    pub meta: SessionMeta,
    pub items: Vec<Value>,
    pub prompt: String,
    pub tools: Vec<Value>,
    pub provider: ProviderKind,
    pub store: Store,
    pub shell: ResolvedShell,
    pub trace: Trace,
    pub cancel: Arc<AtomicBool>,
    pub inbox: QueuedInbox,
    pub steer_tx: Arc<Mutex<Vec<String>>>,
    pub notes: Vec<String>,
    pub steerable: bool,
    pub ws_disabled: bool,
    pub context_est: Option<u64>,
    pub edited_pending: bool,
    pub transcript_sha: String,
    pub saved_len: usize,
    pub saved_bytes: usize,
    /// The last Anthropic request, while its prompt cache is worth keeping warm.
    last_wire: Option<Value>,
    cache_t0: Instant,
    last_cache_tokens: u64,
    keepalive_off: bool,
    pub observer: broadcast::Sender<AgentEvent>,
    pub pre_bash_hook: Option<PreBashHook>,
    pub post_bash_hook: Option<PostBashHook>,
    pub post_turn_hook: Option<PostTurnHook>,
    pub snapshot_gate: Option<Arc<Notify>>,
    pub snapshot_ready: Option<Arc<AtomicBool>>,
    reminder: Reminder,
}

fn sha_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()))
        .unwrap_or_else(|| "the server".into())
}

fn refused_here(msg: &str, api_base: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    let refused = low.contains("connection refused")
        || low.contains("actively refused")
        || low.contains("os error 10061")
        || low.contains("errno 61")
        || low.contains("errno 111");
    let host = host_of(api_base);
    refused && (host == "localhost" || host == "::1" || host == "0.0.0.0" || host.starts_with("127."))
}

/// A certificate that is not trusted stays untrusted, so a retry cannot help.
fn certificate_problem(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("certificate") || low.contains("unknownissuer")
}

/// A tool call's arguments, and why it cannot run as given. Streamed arguments can arrive truncated or mistyped.
fn parse_tool_call(call: &providers::ToolCallRequest) -> (Value, Option<String>) {
    let name = &call.name;
    let args: Value = match serde_json::from_str(&call.arguments) {
        Ok(v) => v,
        Err(e) => {
            let why = format!("{name}: arguments are not valid JSON ({e})");
            return (json!({}), Some(call.invalid.clone().unwrap_or(why)));
        }
    };
    let timeout_ok = match &args["timeout_s"] {
        Value::Null | Value::Number(_) => true,
        Value::String(s) => !s.trim().is_empty() && s.trim().chars().all(|c| c.is_ascii_digit()),
        _ => false,
    };
    let problem = if call.invalid.is_some() {
        call.invalid.clone()
    } else if !args.is_object() {
        Some(format!("{name}: arguments must be a JSON object; nothing was run"))
    } else if name != "bash" {
        Some(format!("unknown tool {name}"))
    } else if !args["command"].is_string() {
        let got: String = args.to_string().chars().take(500).collect();
        Some(format!("{name}: missing or invalid argument(s) command; nothing was run. Received: {got}"))
    } else if !timeout_ok {
        Some("bash: timeout_s must be a number of seconds; nothing was run".into())
    } else {
        None
    };
    (if args.is_object() { args } else { json!({}) }, problem)
}

pub fn error_detail(body: &str) -> String {
    let text = body.trim();
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        let obj = if let Some(arr) = val.as_array() {
            arr.first().unwrap_or(&val)
        } else {
            &val
        };
        let inner = obj.get("error").unwrap_or(obj);
        if let Some(s) = inner.as_str() {
            return s.chars().take(400).collect();
        }
        for key in ["message", "detail", "error_description"] {
            if let Some(s) = inner.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                return s.chars().take(400).collect();
            }
        }
        if let Some(s) = obj.get("detail").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return s.chars().take(400).collect();
        }
        if let Some(details) = obj.get("detail").and_then(Value::as_array) {
            let formatted: Vec<String> = details
                .iter()
                .filter_map(|item| {
                    let msg = item.get("msg").and_then(Value::as_str)?.trim();
                    let loc = item
                        .get("loc")
                        .and_then(Value::as_array)
                        .map(|parts| {
                            parts
                                .iter()
                                .filter_map(|p| {
                                    p.as_str()
                                        .map(ToOwned::to_owned)
                                        .or_else(|| p.as_u64().map(|n| n.to_string()))
                                })
                                .collect::<Vec<_>>()
                                .join(".")
                        })
                        .unwrap_or_default();
                    if loc.is_empty() {
                        Some(msg.to_string())
                    } else {
                        Some(format!("{loc}: {msg}"))
                    }
                })
                .collect();
            if !formatted.is_empty() {
                return formatted.join("; ").chars().take(400).collect();
            }
        }
    }
    let clean = Regex::new(r"<[^>]+>")
        .unwrap()
        .replace_all(text, " ");
    let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = collapsed.chars().take(400).collect();
    if clipped.is_empty() {
        "no details".into()
    } else {
        clipped
    }
}

fn image_input_error(body: &str) -> bool {
    let re = Regex::new(
        r"(?i)input_image image_url normalization error|\binvalid_image(?:_[a-z]+)?\b|\binvalid image\b|\bimage data\b.*\b(?:invalid|valid image|decode)\b",
    )
    .unwrap();
    re.is_match(body)
}

fn unpaired_tool_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)`tool_use` ids were found without `tool_result` blocks|No tool output found for function call|must be followed by tool messages responding to each",
        )
        .unwrap()
    })
}

fn effort_kw_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\beffort\b|\breasoning_effort\b").unwrap())
}

fn image_kw_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:image|vision|multimodal)\b").unwrap())
}

fn reasoning_kw_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)reasoning|encrypted|thinking|signature|thought").unwrap())
}

fn rejects_transcript_edit(status: Option<u16>, code: Option<&str>, body: &str) -> bool {
    if status == Some(400) {
        return true;
    }
    if status == Some(422) {
        static R1: OnceLock<Regex> = OnceLock::new();
        static R2: OnceLock<Regex> = OnceLock::new();
        let msg = error_detail(body);
        let r1 = R1.get_or_init(|| {
            Regex::new(r"(?i)\b(?:messages|input)(?:\[\d+\]|\.\d+)(?:\.content)?(?:\s|:|$)").unwrap()
        });
        let r2 = R2.get_or_init(|| {
            Regex::new(r"(?i)\b(?:missing field|invalid type|unknown variant|unknown field)\b").unwrap()
        });
        return r1.is_match(&msg) && r2.is_match(&msg);
    }
    if matches!(code, Some("validation_error" | "invalid_request_error")) {
        let low = error_detail(body).to_ascii_lowercase();
        return low.contains("no tool call found for function call output") || unpaired_tool_re().is_match(&low);
    }
    false
}

fn strip_image_parts_size(v: &Value, images: &mut usize) -> Value {
    match v {
        Value::Object(map) => {
            if let Some(t) = map.get("type").and_then(Value::as_str) {
                if matches!(t, "input_image" | "image" | "image_url") {
                    *images += 1;
                    return json!({ "type": t });
                }
            }
            let out: serde_json::Map<String, Value> = map
                .iter()
                .map(|(k, val)| (k.clone(), strip_image_parts_size(val, images)))
                .collect();
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(|x| strip_image_parts_size(x, images)).collect()),
        _ => v.clone(),
    }
}

pub fn text_size(items: &[Value]) -> (usize, usize) {
    let mut images = 0usize;
    let stripped = Value::Array(items.iter().map(|it| strip_image_parts_size(it, &mut images)).collect());
    (serde_json::to_string(&stripped).unwrap_or_default().chars().count(), images)
}

pub fn estimate_edited_tokens(t0: u64, before: &[Value], after: &[Value]) -> (Option<u64>, usize, usize) {
    let (b, bi) = text_size(before);
    let (a, ai) = text_size(after);
    if t0 == 0 || b == 0 {
        return (None, bi, ai);
    }
    let text = (t0 as i64 - (bi as i64) * IMAGE_TOKENS_EST).max(0) as f64;
    let est = (text * (a as f64) / (b as f64) + ((ai as i64) * IMAGE_TOKENS_EST) as f64).round().max(0.0) as u64;
    (Some(est), bi, ai)
}

fn image_payload(part: &Value) -> String {
    if part.get("type").and_then(Value::as_str) == Some("image") {
        let src = &part["source"];
        return src
            .get("data")
            .or_else(|| src.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }
    match part.get("image_url") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(m)) => m.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
        _ => String::new(),
    }
}

fn decode_image_dims(payload: &str) -> ViewedImageInfo {
    let b64 = payload.split_once("base64,").map(|(_, rest)| rest).unwrap_or(payload);
    let kb = ((b64.len() * 3) / 4 / 1024) as u64;
    let prefix: String = b64.chars().take(16384).collect();
    if let Ok(head) = B64.decode(prefix.as_bytes()) {
        if head.len() >= 24 && &head[..8] == b"\x89PNG\r\n\x1a\n" {
            let w = u32::from_be_bytes([head[16], head[17], head[18], head[19]]);
            let h = u32::from_be_bytes([head[20], head[21], head[22], head[23]]);
            return ViewedImageInfo { kb, w: Some(w), h: Some(h) };
        }
        if head.len() >= 10 && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a") {
            let w = u16::from_le_bytes([head[6], head[7]]) as u32;
            let h = u16::from_le_bytes([head[8], head[9]]) as u32;
            return ViewedImageInfo { kb, w: Some(w), h: Some(h) };
        }
    }
    ViewedImageInfo { kb, w: None, h: None }
}

fn flatten_edit_tokens(val: &Value, out: &mut Vec<(&'static str, String)>) {
    match val {
        Value::String(s) => out.push(("t", s.clone())),
        Value::Array(arr) => {
            for v in arr {
                flatten_edit_tokens(v, out);
            }
        }
        Value::Object(map) => {
            let t = map.get("type").and_then(Value::as_str);
            if matches!(t, Some("input_image" | "image" | "image_url")) {
                out.push(("i", image_payload(val)));
            } else if matches!(t, None | Some("text" | "input_text" | "output_text"))
                && map.get("text").and_then(Value::as_str).is_some()
                && !map.contains_key("content")
            {
                out.push(("t", map["text"].as_str().unwrap_or("").to_string()));
            } else {
                let mut own = map.clone();
                own.remove("content");
                let is_user = own.get("role").and_then(Value::as_str) == Some("user")
                    && matches!(own.get("type").and_then(Value::as_str), None | Some("message"));
                let tag = if is_user { "u" } else { "o" };
                let s = serde_json::to_string(&Value::Object(own)).unwrap_or_default();
                out.push((tag, s));
                if let Some(c) = map.get("content") {
                    flatten_edit_tokens(c, out);
                }
            }
        }
        Value::Null => {}
        other => out.push(("o", other.to_string())),
    }
}

pub fn viewed_images(before: &[Value], after: &[Value]) -> Option<Vec<ViewedImageInfo>> {
    let mut a = Vec::new();
    let mut b = Vec::new();
    for v in before {
        flatten_edit_tokens(v, &mut a);
    }
    for v in after {
        flatten_edit_tokens(v, &mut b);
    }
    let had: HashSet<String> = a.iter().filter(|(k, _)| *k == "i").map(|(_, d)| d.clone()).collect();
    let added: Vec<String> = b
        .iter()
        .filter(|(k, d)| *k == "i" && !had.contains(d))
        .map(|(_, d)| d.clone())
        .collect();
    if added.is_empty() {
        return None;
    }
    let a_no_img: Vec<_> = a.into_iter().filter(|(k, _)| *k != "i").collect();
    let b_no_img: Vec<_> = b.into_iter().filter(|(k, _)| *k != "i").collect();
    let mut i = 0usize;
    let mut label = 0usize;
    for tok in &b_no_img {
        if i < a_no_img.len() && *tok == a_no_img[i] {
            i += 1;
        } else if tok.0 == "t" {
            label += tok.1.chars().count();
        } else if tok.0 != "u" {
            return None;
        }
    }
    if i < a_no_img.len() || label > VIEW_LABEL_CHARS {
        return None;
    }
    Some(added.iter().map(|d| decode_image_dims(d)).collect())
}

impl Agent {
    pub fn open(session_dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(session_dir)?;
        fs::create_dir_all(session_dir.join(".state"))?;
        fs::create_dir_all(session_dir.join("log").join("outputs"))?;

        let cfg_path = session_dir.join("config.json");
        let mut cfg: AgentConfig = if cfg_path.is_file() {
            let txt = fs::read_to_string(&cfg_path)?;
            AgentConfig::from_json(txt.trim_start_matches('\u{feff}')).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: {e}", cfg_path.display()))
            })?
        } else {
            let def = AgentConfig::default();
            win::atomic_write_json(&cfg_path, &serde_json::to_value(&def).unwrap())?;
            def
        };
        if cfg.workdir.is_empty() {
            cfg.workdir = std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".into());
        }

        let meta_path = session_dir.join(".state").join("meta.json");
        let mut meta: SessionMeta = if meta_path.is_file() {
            fs::read_to_string(&meta_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        } else {
            SessionMeta::default()
        };
        if meta.session_id.is_empty() {
            meta.session_id = Uuid::new_v4().to_string();
        }
        if meta.t0 <= 0.0 {
            meta.t0 = auth::now_epoch();
        }
        if meta.started_at.is_none() {
            meta.started_at = Some(chrono::Utc::now().to_rfc3339());
        }

        let provider = ProviderKind::from_name(&cfg.provider);
        let prompt_path = session_dir.join("prompt.md");
        let prompt_raw = if prompt_path.is_file() {
            fs::read_to_string(&prompt_path)?
        } else {
            win::atomic_write(&prompt_path, PROMPT_MD.as_bytes())?;
            PROMPT_MD.to_string()
        };
        let tpath = session_dir.join("transcript.json").to_string_lossy().into_owned();
        let mut prompt = prompt_raw
            .replace("{transcript_path}", &tpath)
            .replace("{image_part}", provider.image_part_hint());
        if cfg.progress_updates {
            prompt.push_str(crate::progress::PROMPT);
        }

        let user = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_else(|_| "user".into());
        let tools = tool_specs(&user);
        let trace = Trace::open(session_dir);
        let (observer, _) = broadcast::channel(512);

        let mut agent = Self {
            dir: session_dir.to_path_buf(),
            edited_pending: meta.transcript_edit_pending,
            transcript_sha: meta.transcript_sha.clone(),
            cfg,
            meta,
            items: Vec::new(),
            prompt,
            tools,
            provider,
            store: Store::default(),
            shell: win::resolve_shell(),
            trace,
            cancel: Arc::new(AtomicBool::new(false)),
            inbox: Arc::new(Mutex::new(VecDeque::new())),
            steer_tx: Arc::new(Mutex::new(Vec::new())),
            notes: Vec::new(),
            steerable: false,
            ws_disabled: false,
            context_est: None,
            saved_len: 0,
            saved_bytes: 0,
            last_wire: None,
            cache_t0: Instant::now(),
            last_cache_tokens: 0,
            keepalive_off: false,
            observer,
            pre_bash_hook: None,
            post_bash_hook: None,
            post_turn_hook: None,
            snapshot_gate: None,
            snapshot_ready: None,
            reminder: Reminder::new(),
        };
        agent.load_transcript()?;
        providers::pair_calls(agent.provider, &mut agent.items, NO_RESULT);
        Ok(agent)
    }

    pub fn reload_prompt(&mut self) {
        let raw = fs::read_to_string(self.dir.join("prompt.md")).unwrap_or_else(|_| PROMPT_MD.to_string());
        let tpath = self.dir.join("transcript.json").to_string_lossy().into_owned();
        let mut prompt = raw
            .replace("{transcript_path}", &tpath)
            .replace("{image_part}", self.provider.image_part_hint());
        if self.cfg.progress_updates {
            prompt.push_str(crate::progress::PROMPT);
        }
        self.prompt = prompt;
    }

    pub fn transcript_path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    pub fn load_transcript(&mut self) -> std::io::Result<bool> {
        let p = self.transcript_path();
        if !p.is_file() {
            return Ok(false);
        }
        let raw = fs::read(&p)?;
        let parsed: Value = match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(_) => {
                let good = self.dir.join(".state").join("transcript.last_good.json");
                if good.is_file() {
                    let graw = fs::read(good)?;
                    let gv: Value = serde_json::from_slice(&graw)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    let arr = gv
                        .as_array()
                        .or_else(|| gv.get("items").and_then(Value::as_array))
                        .cloned()
                        .unwrap_or_default();
                    self.items = arr;
                    self.saved_len = self.items.len();
                    self.saved_bytes = graw.len();
                    self.transcript_sha = String::new();
                    return Ok(!self.items.is_empty());
                }
                return Ok(false);
            }
        };
        let arr = if let Some(a) = parsed.as_array() {
            a.clone()
        } else if let Some(a) = parsed.get("items").and_then(Value::as_array) {
            a.clone()
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "transcript.json must be {\"items\": [...]}",
            ));
        };
        self.items = arr;
        self.saved_len = self.items.len();
        self.saved_bytes = raw.len();
        self.transcript_sha = sha_hex(&raw);
        Ok(!self.items.is_empty())
    }

    pub fn save_transcript_with(&mut self, good: bool) -> std::io::Result<()> {
        let p = self.transcript_path();
        self.meta.transcript_edit_pending = self.edited_pending;
        let payload = json!({ "items": self.items });
        let mut raw = serde_json::to_vec_pretty(&payload)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        raw.push(b'\n');
        win::atomic_write(&p, &raw)?;
        self.saved_bytes = raw.len();
        self.transcript_sha = sha_hex(&raw);
        self.saved_len = self.items.len();
        self.meta.transcript_sha = self.transcript_sha.clone();
        if good && !self.edited_pending {
            let _ = win::atomic_write(&self.dir.join(".state").join("transcript.last_good.json"), &raw);
        }
        Ok(())
    }

    pub fn save_transcript(&mut self) -> std::io::Result<()> {
        self.save_transcript_with(true)
    }

    pub fn save_meta(&mut self) -> std::io::Result<()> {
        self.meta.elapsed_s = ((auth::now_epoch() - self.meta.t0) * 10.0).round() / 10.0;
        let val = serde_json::to_value(&self.meta).unwrap_or_else(|_| json!({}));
        win::atomic_write_json(&self.dir.join(".state").join("meta.json"), &val)
    }

    pub fn save_config(&self) -> std::io::Result<()> {
        let val = serde_json::to_value(&self.cfg).unwrap_or_else(|_| json!({}));
        win::atomic_write_json(&self.dir.join("config.json"), &val)
    }

    pub fn journal(&self, kind: &str, payload: Value) {
        let mut obj = payload.as_object().cloned().unwrap_or_default();
        obj.insert("kind".into(), json!(kind));
        obj.insert("ts".into(), json!(auth::now_epoch()));
        obj.insert("turn".into(), json!(self.meta.turn));
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("log").join("journal.jsonl"))
        {
            let _ = writeln!(f, "{}", Value::Object(obj));
        }
    }

    pub fn queue_message(&self, text: String) {
        let mut q = self.inbox.lock().unwrap();
        q.push_back((text.clone(), Vec::new()));
        if self.steerable && self.provider == ProviderKind::Responses {
            self.steer_tx.lock().unwrap().push(text);
        }
    }

    pub fn unqueue_message(&self, text: &str) -> bool {
        let mut q = self.inbox.lock().unwrap();
        if let Some(pos) = q.iter().rposition(|(x, imgs)| x == text && imgs.is_empty()) {
            q.remove(pos);
            let mut steer = self.steer_tx.lock().unwrap();
            if let Some(i) = steer.iter().rposition(|x| x == text) {
                steer.remove(i);
            }
            return true;
        }
        false
    }

    /// Acquires non-blocking per-session Win32 file lock so two processes cannot corrupt the session simultaneously.
    pub fn try_session_lock(&self) -> std::io::Result<FileLock> {
        FileLock::acquire(&self.dir.join(".state").join("session.lock"), true)
    }

    /// Picks up changes made to the session by another Freehand process (e.g. `freehand web`) between turns.
    pub fn sync_from_disk(&mut self) -> bool {
        let Ok(raw_meta) = fs::read_to_string(self.dir.join(".state").join("meta.json")) else {
            return false;
        };
        let Ok(disk_meta) = serde_json::from_str::<SessionMeta>(&raw_meta) else {
            return false;
        };
        if disk_meta.transcript_sha.is_empty() || disk_meta.transcript_sha == self.transcript_sha {
            return false;
        }
        let Ok(raw_t) = fs::read(self.transcript_path()) else {
            return false;
        };
        if sha_hex(&raw_t) != disk_meta.transcript_sha {
            return false;
        }
        self.meta = disk_meta;
        self.edited_pending = self.meta.transcript_edit_pending;
        let _ = self.load_transcript();
        self.context_est = None;
        true
    }

    fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let joined = self.notes.drain(..).collect::<Vec<_>>().join("\n");
            self.items.push(providers::note_item(self.provider, &joined));
        }
    }

    pub fn sync_transcript_edits(&mut self, when: &str) {
        let p = self.transcript_path();
        let Ok(raw) = fs::read(&p) else { return };
        let new_sha = sha_hex(&raw);
        if new_sha == self.transcript_sha {
            return;
        }
        let tail = if self.saved_len < self.items.len() {
            self.items[self.saved_len..].to_vec()
        } else {
            Vec::new()
        };
        let parsed: Result<Vec<Value>, String> = serde_json::from_slice::<Value>(&raw)
            .map_err(|e| e.to_string())
            .and_then(|val| {
                let arr = val
                    .as_array()
                    .or_else(|| val.get("items").and_then(Value::as_array))
                    .cloned()
                    .ok_or_else(|| "expected {\"items\": [...]}".to_string())?;
                if !arr.iter().all(Value::is_object) {
                    return Err("every transcript item must be an object".into());
                }
                Ok(arr)
            });

        let edited = match parsed {
            Ok(items) => items,
            Err(err) => {
                self.notes.push(format!(
                    "[harness] transcript.json was edited but could not be loaded ({err}); the previous transcript is used."
                ));
                self.transcript_sha = new_sha;
                return;
            }
        };

        let before_count = self.saved_len.min(self.items.len());
        let old = self.items[..before_count].to_vec();
        let t0 = self.context_est.unwrap_or(self.meta.last_context_tokens);
        let (t1, i0, i1) = estimate_edited_tokens(t0, &old, &edited);
        self.context_est = t1;
        let viewed = if when != "between turns" {
            viewed_images(&old, &edited)
        } else {
            None
        };

        if let Ok(prev_json) = serde_json::to_vec(&json!({ "items": old })) {
            let _ = win::atomic_write(&self.dir.join(".state").join("transcript.prev.json"), &prev_json);
        }

        let after_count = edited.len();
        self.items = edited;
        self.items.extend_from_slice(&tail);
        self.transcript_sha = new_sha;
        self.edited_pending = true;
        self.meta.transcript_edits += 1;

        let kept_note = if tail.is_empty() {
            String::new()
        } else {
            format!("; the {} items of the current turn were appended after them", tail.len())
        };
        self.notes.push(format!(
            "[harness] loaded your edited transcript.json ({before_count} -> {after_count} items{kept_note})."
        ));
        self.journal(
            "transcript_edit",
            json!({
                "when": when,
                "items_before": before_count,
                "items_after": after_count,
                "tail": tail.len(),
                "bytes_before": self.saved_bytes,
                "bytes_after": raw.len(),
                "tokens_before": (t0 > 0).then_some(t0),
                "tokens_after_est": t1,
                "images_before": i0,
                "images_after": i1,
                "viewed": viewed,
            }),
        );

        if let Some(v) = viewed {
            let _ = self.observer.send(AgentEvent::ViewedImages {
                viewed: v,
                tokens_before: (t0 > 0).then_some(t0),
                tokens_after_est: t1,
            });
        } else {
            let _ = self.observer.send(AgentEvent::TranscriptEdit {
                when: when.to_string(),
                before: before_count,
                after: after_count,
                tokens_before: (t0 > 0).then_some(t0),
                tokens_after_est: t1,
                images_before: i0,
                images_after: i1,
            });
        }
    }

    pub fn add_user_context(&mut self, text: &str) -> Result<(), String> {
        let _lock = self.try_session_lock().map_err(|e| e.to_string())?;
        self.sync_from_disk();
        self.sync_transcript_edits("between turns");
        self.items.push(providers::user_item(self.provider, text, &[]));
        self.journal("user", json!({ "text": text, "context_only": true }));
        self.save_transcript().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn switch_api(
        &mut self,
        model: &str,
        provider_name: &str,
        api_base: &str,
        api_key_env: Option<String>,
        auth_mode: &str,
        accounts: Option<Value>,
    ) -> Result<(), String> {
        self.sync_transcript_edits("between turns");
        let old_kind = self.provider;
        let new_kind = ProviderKind::from_name(provider_name);
        let converted = providers::convert_transcript(&self.items, old_kind, new_kind);
        let before = self.items.len();
        let prev_model = self.cfg.model.clone();
        self.items = converted;
        self.cfg.model = model.to_string();
        self.cfg.provider = provider_name.to_string();
        self.cfg.api_base = api_base.to_string();
        self.cfg.api_key_env = api_key_env;
        self.cfg.auth = auth_mode.to_string();
        self.cfg.accounts = accounts;
        self.provider = new_kind;
        self.ws_disabled = false;
        self.edited_pending = false;
        self.reload_prompt();
        if before > 0 {
            self.notes.push(format!(
                "[harness] the person switched the model from {prev_model} to {model}. {} was converted to the {} API format; earlier reasoning could not be carried over.",
                self.transcript_path().display(),
                providers::format_name(provider_name)
            ));
            self.journal(
                "api_switch",
                json!({
                    "model": model,
                    "before": old_kind.as_str(),
                    "after": provider_name,
                    "items_before": before,
                    "items_after": self.items.len(),
                }),
            );
            let _ = self.save_transcript();
            let _ = self.save_meta();
        }
        Ok(())
    }

    async fn resolve_credential(&self, force_refresh: bool) -> Result<(Option<String>, String), AuthError> {
        self.cfg.credential(&self.store, force_refresh).await
    }

    /// Prices per token for a request of `inp` input tokens.
    fn rates(&self, inp: u64) -> Option<TokenRates> {
        if let Some(pr) = self.cfg.pricing_per_token.as_ref().and_then(Value::as_object) {
            let n = |k: &str| pr.get(k).and_then(Value::as_f64);
            let input = n("input").unwrap_or(0.0);
            return Some(TokenRates {
                input,
                cached_input: n("cached_input").unwrap_or(0.0),
                cache_write: n("cache_write").unwrap_or(input),
                output: n("output").unwrap_or(0.0),
            });
        }
        let p = lookup_pricing(&self.cfg.model)?;
        Some(p.long.filter(|_| inp > p.long_above).unwrap_or(p.standard))
    }

    fn apply_usage(&mut self, resp: &NormalizedResponse, latency_s: f64) {
        let u = &resp.usage;
        let inp = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let details = &u["input_tokens_details"];
        let cached = details.get("cached_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_write = details.get("cache_write_tokens").and_then(Value::as_u64).unwrap_or(0);
        let out = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        let reasoning = u
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        self.meta.input_tokens += inp;
        self.meta.cached_tokens += cached;
        self.meta.cache_write_tokens += cache_write;
        self.meta.output_tokens += out;
        self.meta.reasoning_tokens += reasoning;
        // Exact match with upstream runtime/agent.py line 1390: last_context_tokens tracks the prompt size (inp).
        self.meta.last_context_tokens = inp;
        self.context_est = None;
        self.meta.model_latency_s = ((self.meta.model_latency_s + latency_s) * 10.0).round() / 10.0;

        if let Some(rates) = self.rates(inp) {
            let plain = inp.saturating_sub(cached + cache_write) as f64;
            let step_cost = plain * rates.input
                + (cached as f64) * rates.cached_input
                + (cache_write as f64) * rates.cache_write
                + (out as f64) * rates.output;
            self.meta.cost_usd = ((self.meta.cost_usd + step_cost) * 1_000_000.0).round() / 1_000_000.0;
        } else if let Some(c) = u.get("cost_usd").and_then(Value::as_f64) {
            self.meta.cost_usd = ((self.meta.cost_usd + c) * 1_000_000.0).round() / 1_000_000.0;
        } else {
            self.meta.cost_known = false;
        }

        self.journal(
            "model_call",
            json!({
                "model": resp.model.as_deref().unwrap_or(&self.cfg.model),
                "request_model": self.cfg.model,
                "status": resp.status,
                "input_tokens": inp,
                "cached_tokens": cached,
                "cache_write_tokens": cache_write,
                "output_tokens": out,
                "reasoning_tokens": reasoning,
                "latency_s": (latency_s * 10.0).round() / 10.0,
            }),
        );
    }

    pub fn status_line(&self) -> String {
        let m = &self.meta;
        let cost = if m.cost_known {
            format!(" | ${:.2}", m.cost_usd)
        } else {
            String::new()
        };
        let win = self
            .cfg
            .context_window
            .map(|w| format!(" / {}", fmt_commas(w)))
            .unwrap_or_default();
        let mins = (auth::now_epoch() - m.t0).max(0.0) / 60.0;
        format!(
            "[harness] turn {} | context {}{} tokens | total in {} (cached {}) out {}{} | {:.1} min elapsed",
            m.turn,
            fmt_commas(m.last_context_tokens),
            win,
            fmt_commas(m.input_tokens),
            fmt_commas(m.cached_tokens),
            fmt_commas(m.output_tokens),
            cost,
            mins
        )
    }

    pub fn failure_text(&self, status: Option<u16>, code: Option<&str>, body: &str, retried_s: f64) -> String {
        let host = host_of(&self.cfg.api_base);
        let mut detail = error_detail(body);
        if !detail.ends_with(['.', '!', '?']) && !detail.contains("http") {
            detail.push('.');
        }
        let chatgpt = self.meta.auth == "chatgpt";
        let env = self.cfg.key_env().unwrap_or("");
        let retried = if retried_s > 0.5 {
            format!(", still after retrying for {retried_s:.0}s")
        } else {
            String::new()
        };
        if let Some(code_str) = code.filter(|c| !c.is_empty()) {
            match code_str {
                c if c.starts_with("subscription_sharing_") => {
                    return format!(
                        "Usage limit reached on your ChatGPT plan (manage: {}, or switch to an API key with `/login`): {detail}",
                        auth::USAGE_URL
                    );
                }
                "insufficient_quota" | "quota_exceeded" | "billing_hard_limit_reached" | "usage_limit_reached" => {
                    return format!(
                        "{host} billing/quota limit reached ({code_str}): {detail} Add credit or switch providers with `/login`."
                    );
                }
                "invalid_api_key" | "authentication_error" => {
                    return format!(
                        "{host} rejected your API credentials ({code_str}): {detail} Run `/login` to update credentials."
                    );
                }
                "permission_error"
                | "chatpass_v2_scope_not_authorized"
                | "chatpass_v2_invalid_authorization_context" => {
                    return format!("{host} denied permission ({code_str}): {detail}");
                }
                "model_not_found" => {
                    return format!(
                        "{host} could not find model `{}`: {detail} Choose another model with `/model`.",
                        self.cfg.model
                    );
                }
                "context_length_exceeded" => {
                    return format!(
                        "{host} context window exceeded: {detail} Compact history or start a `/new` session."
                    );
                }
                "content_policy_violation" => {
                    return format!("{host} blocked the request due to content policy: {detail}");
                }
                "invalid_request_error" if status.is_none() => {
                    return format!("{host} rejected the request: {detail}");
                }
                _ => {}
            }
        }
        match status {
            None if code.is_some() => format!(
                "{host} reported an API error ({}){retried}: {detail}",
                code.unwrap_or("")
            ),
            None | Some(0) => {
                let tls_hint = if detail.to_ascii_lowercase().contains("certificate")
                    || detail.to_ascii_lowercase().contains("tls")
                    || detail.to_ascii_lowercase().contains("unknownissuer")
                {
                    " (if behind a corporate proxy, set SSL_CERT_FILE to your root CA PEM)"
                } else {
                    ""
                };
                format!("Connection error talking to {host}{retried}: {detail}{tls_hint}")
            }
            Some(401) if !chatgpt && env.is_empty() => format!(
                "{host} asked for an API key and none was sent (HTTP 401): {detail} Name the variable that holds the key with --api-key-env."
            ),
            Some(401) => {
                let fix = if chatgpt {
                    "Run `/login` to sign in again.".to_string()
                } else {
                    format!("Check the key in ${env}, or save a new one with `/login` (or `freehand login` from shell).")
                };
                format!(
                    "{host} did not accept the {} (HTTP 401): {detail} {fix}",
                    if chatgpt { "ChatGPT sign-in" } else { "API key" }
                )
            }
            Some(402) => format!("{host} says the account has no credit or quota left (HTTP 402): {detail}"),
            Some(403) => format!("{host} refused the request (HTTP 403): {detail}"),
            Some(404) => format!(
                "{host} does not know the model {} or the address (HTTP 404): {detail} Pick another model with /model, or check api_base.",
                self.cfg.model
            ),
            Some(413) => format!("The request is too large for {host} (HTTP 413): {detail}"),
            Some(429) => format!("{host} is limiting requests from this account (HTTP 429){retried}: {detail}"),
            Some(s) if s >= 500 => format!("{host} is failing (HTTP {s}){retried}: {detail}"),
            Some(200) => format!("{host} sent a reply that could not be read{retried}: {detail}"),
            Some(s) => format!("{host} answered HTTP {s}: {detail}"),
        }
    }

    pub async fn compact_context(&mut self, force: bool) -> bool {
        let mut opts = self.cfg.compaction.clone();
        let before = self
            .context_est
            .unwrap_or_else(|| compaction::estimate_tokens(&Value::Array(self.items.clone())));
        if !opts.enabled {
            opts.threshold_tokens = None;
        }
        let limit = opts.threshold(&self.cfg.provider, &self.cfg.model, self.cfg.context_window);
        if !force && limit.is_none_or(|l| before <= l) {
            return false;
        }
        let budget = opts.resolve_for(&self.cfg.provider, &self.cfg.model);
        let Some(plan) = compaction::prepare(&self.items, budget.keep_recent_tokens) else {
            return false;
        };
        if self.cancel.load(Ordering::SeqCst) {
            return false;
        }

        let reason = if force {
            "overflow"
        } else if self.cfg.compaction.enabled {
            "threshold"
        } else {
            "fallback"
        };
        let _ = self.observer.send(AgentEvent::CompactionStart {
            tokens_before: before,
            reason: reason.to_string(),
        });

        let original = self.items.clone();
        let original_sha = self.transcript_sha.clone();
        let saved_ctx = self.meta.last_context_tokens;
        let saved_est = self.context_est;

        let mut summary_parts = Vec::new();
        let tasks = if plan.prefix.is_empty() {
            vec![(plan.history, plan.previous, false)]
        } else {
            vec![(plan.history, plan.previous, false), (plan.prefix, String::new(), true)]
        };

        for (messages, previous, split) in tasks {
            if messages.is_empty() && previous.is_empty() {
                continue;
            }
            let as_resp = providers::convert_transcript(&messages, self.provider, ProviderKind::Responses);
            let conv = compaction::serialize_responses_items(&as_resp);
            let mut prompt_text = format!("<conversation>\n{conv}\n</conversation>\n\n");
            if !previous.is_empty() {
                prompt_text.push_str(&format!("<previous-summary>\n{previous}\n</previous-summary>\n\n"));
            }
            prompt_text.push_str(if split { compaction::SPLIT_FORMAT } else { compaction::FORMAT });

            let req_items = vec![providers::user_item(self.provider, &prompt_text, &[])];
            let Ok((token, auth_mode)) = self.resolve_credential(false).await else {
                let _ = self.observer.send(AgentEvent::Compaction {
                    tokens_before: before,
                    estimated_after: before,
                    error: Some("no credentials for summary".into()),
                    fallback: !self.cfg.compaction.enabled,
                });
                return false;
            };
            let is_plan = auth_mode == "chatgpt";
            let cap = self.cfg.max_output_tokens.unwrap_or(16_384).max(256);
            let params = CallParams {
                kind: self.provider,
                model: &self.cfg.model,
                api_base: &self.cfg.api_base,
                token: token.as_deref(),
                auth_mode: &auth_mode,
                is_chatgpt_plan: is_plan,
                session_id: &self.meta.session_id,
                prompt: compaction::SYSTEM_PROMPT,
                items: &req_items,
                tools: &[],
                stream: self.cfg.stream,
                prompt_cache_key: self.cfg.prompt_cache_key,
                reasoning_effort: &self.cfg.reasoning_effort,
                reasoning_summary: None,
                service_tier: self.cfg.service_tier.as_deref(),
                max_output_tokens: Some(cap),
                parallel_tool_calls: true,
                accounts: self.cfg.accounts.as_ref(),
                send_reasoning: self.cfg.send_reasoning.as_ref(),
                request_extra: None,
                stream_idle_timeout_ms: self.cfg.stream_idle_timeout_ms,
                steerable: false,
                ws_disabled: true,
                on_stream: None,
                cancel: self.cancel.clone(),
                steer_rx: None,
            };
            let t0 = Instant::now();
            match providers::send_model_call(&params).await {
                Ok(resp) => {
                    self.apply_usage(&resp, t0.elapsed().as_secs_f64());
                    self.meta.last_context_tokens = saved_ctx;
                    self.context_est = saved_est;
                    let (_, calls, reply) = providers::digest_response(self.provider, &resp, false);
                    if resp.status != "completed" || !calls.is_empty() || reply.trim().is_empty() || resp.refusal.is_some() {
                        let _ = self.observer.send(AgentEvent::Compaction {
                            tokens_before: before,
                            estimated_after: before,
                            error: Some("summary was empty, incomplete, or refused".into()),
                            fallback: !self.cfg.compaction.enabled,
                        });
                        return false;
                    }
                    let heading = if split { "## Current Task (Early Messages)\n" } else { "" };
                    summary_parts.push(format!("{heading}{}", reply.trim()));
                }
                Err(e) => {
                    let _ = self.observer.send(AgentEvent::Compaction {
                        tokens_before: before,
                        estimated_after: before,
                        error: Some(e.to_string()),
                        fallback: !self.cfg.compaction.enabled,
                    });
                    return false;
                }
            }
        }

        let summary = summary_parts.join("\n\n");
        let summary_text = format!("{}{summary}{}", compaction::PREFIX, compaction::SUFFIX);
        let mut replacement = vec![providers::user_item(self.provider, &summary_text, &[])];
        replacement.extend(plan.kept);

        let est_after = compaction::estimate_tokens(&Value::Array(replacement.clone()));
        if summary.is_empty() || est_after >= compaction::estimate_tokens(&Value::Array(original.clone())) {
            let _ = self.observer.send(AgentEvent::Compaction {
                tokens_before: before,
                estimated_after: before,
                error: Some("the summary would not reduce the context".into()),
                fallback: !self.cfg.compaction.enabled,
            });
            return false;
        }

        let _ = self.trace.edit(self.meta.turn, "compaction", &original, &replacement, auth::now_epoch());
        self.sync_transcript_edits("compaction");
        if self.transcript_sha != original_sha {
            let _ = self.observer.send(AgentEvent::Compaction {
                tokens_before: before,
                estimated_after: before,
                error: Some("the transcript changed while summarizing; kept the edit".into()),
                fallback: !self.cfg.compaction.enabled,
            });
            return false;
        }

        let archive = self.dir.join("log").join("outputs").join(format!(
            "compaction-{:04}-{}.json",
            self.meta.turn,
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let _ = win::atomic_write_json(&archive, &json!({ "items": original }));
        self.items = replacement;
        self.context_est = Some(est_after);
        self.edited_pending = true;
        let _ = self.save_transcript();
        let _ = self.save_meta();
        let fallback = !self.cfg.compaction.enabled;
        self.journal(
            "compaction",
            json!({
                "tokens_before": before,
                "estimated_tokens_after": est_after,
                "archive": archive.to_string_lossy(),
                "reason": reason,
                "fallback": fallback,
            }),
        );
        let _ = self.observer.send(AgentEvent::Compaction {
            tokens_before: before,
            estimated_after: est_after,
            error: None,
            fallback,
        });
        true
    }

    pub fn interrupted(&mut self, kept_partial: Option<&str>) {
        if let Some(partial) = kept_partial.filter(|s| !s.trim().is_empty()) {
            self.journal("assistant", json!({ "text": partial }));
            self.items.push(providers::assistant_said_item(self.provider, partial));
        }
        providers::pair_calls(self.provider, &mut self.items, "[interrupted by the user before this finished]");
        self.notes.push("[harness] the user interrupted your previous turn.".into());
        self.journal("interrupt", json!({}));
        self.meta.status = "idle".into();
        self.cancel.store(false, Ordering::SeqCst);
        let _ = self.save_transcript();
        let _ = self.save_meta();
    }

    /// Runs one full user prompt turn (`submit` -> tool loop -> reply/stop) inside the Windows session lock.
    pub async fn run_turn(&mut self, user_text: &str, images: &[(&str, &[u8])]) -> Result<String, String> {
        let _lock = self.try_session_lock().map_err(|e| e.to_string())?;
        self.sync_from_disk();
        self.cancel.store(false, Ordering::SeqCst);
        self.reminder.reset_turn();
        self.sync_transcript_edits("between turns");
        self.flush_notes();

        providers::pair_calls(self.provider, &mut self.items, NO_RESULT);
        self.items.push(providers::user_item(self.provider, user_text, images));
        self.meta.status = "running".into();
        self.save_transcript().map_err(|e| e.to_string())?;
        self.journal("user", json!({ "text": user_text, "images": images.len() }));

        let max_turns = self.cfg.max_turns.unwrap_or(u64::MAX);
        let mut final_text = String::new();
        let mut turns_in_run = 0u64;
        let mut empty_replies = 0u32;
        let mut overflow_compacted = false;

        loop {
            if self.cancel.load(Ordering::SeqCst) {
                self.interrupted(None);
                let _ = self.observer.send(AgentEvent::TurnEnd {
                    status: "interrupted".into(),
                    summary: "Interrupted by user".into(),
                });
                return Ok(final_text);
            }
            if turns_in_run >= max_turns {
                let summary = format!("max_turns={:?} reached", self.cfg.max_turns);
                self.meta.status = "stopped_max_turns".into();
                self.meta.finish_summary = Some(summary.clone());
                let _ = self.save_meta();
                let _ = self.observer.send(AgentEvent::TurnEnd {
                    status: "stopped_max_turns".into(),
                    summary,
                });
                return Ok(final_text);
            }
            if let Some(cap) = self.cfg.max_cost_usd {
                // With no known price the running total stays at zero, so the cap would never trigger; stop instead.
                if !self.meta.cost_known || self.meta.cost_usd >= cap {
                    let summary = if self.meta.cost_known {
                        format!("max_cost_usd={cap} reached")
                    } else {
                        format!("max_cost_usd={cap} is set but the cost of this model is unknown")
                    };
                    self.meta.status = "stopped_max_cost".into();
                    self.meta.finish_summary = Some(summary.clone());
                    let _ = self.save_meta();
                    let _ = self.observer.send(AgentEvent::TurnEnd {
                        status: "stopped_max_cost".into(),
                        summary,
                    });
                    return Ok(final_text);
                }
            }

            // Drain any queued messages arrived before this model step
            {
                let mut q = self.inbox.lock().unwrap();
                self.steer_tx.lock().unwrap().clear(); // delivered here, so it must not be steered in as well
                while let Some((msg, imgs)) = q.pop_front() {
                    let refs: Vec<(&str, &[u8])> = imgs.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
                    self.items.push(providers::user_item(self.provider, &msg, &refs));
                    self.journal("user", json!({ "text": msg, "queued": true, "images": imgs.len() }));
                    let _ = self.observer.send(AgentEvent::Delivered { text: msg, steered: false });
                }
            }

            self.sync_transcript_edits("before the call");
            self.flush_notes();
            self.meta.turn += 1;
            self.meta.model_calls += 1;
            turns_in_run += 1;
            if !overflow_compacted {
                let _ = self.compact_context(false).await;
            }
            let _ = self.observer.send(AgentEvent::ModelCall {
                turn: self.meta.turn,
                model: self.cfg.model.clone(),
            });

            let resp = match self.call_with_retry().await {
                Ok(r) => {
                    overflow_compacted = false;
                    self.edited_pending = false;
                    r
                }
                Err(CallError::Cancelled) => {
                    self.interrupted(None);
                    let _ = self.observer.send(AgentEvent::TurnEnd {
                        status: "interrupted".into(),
                        summary: "Interrupted by user".into(),
                    });
                    return Ok(final_text);
                }
                Err(CallError::NeedLogin(msg)) => {
                    self.meta.status = "error".into();
                    self.meta.finish_summary = Some(msg.clone());
                    let _ = self.save_meta();
                    let _ = self.observer.send(AgentEvent::TurnEnd {
                        status: "error".into(),
                        summary: msg.clone(),
                    });
                    return Err(msg);
                }
                Err(CallError::Model { status, code, body, retried_s }) => {
                    if status == Some(400) && effort_kw_re().is_match(&body) {
                        let msg = self.failure_text(status, code.as_deref(), &body, retried_s);
                        self.meta.status = "error".into();
                        let _ = self.save_meta();
                        let _ = self.observer.send(AgentEvent::TurnEnd { status: "error".into(), summary: msg.clone() });
                        return Err(msg);
                    }
                    if compaction::is_overflow_error(status, code.as_deref(), &body) {
                        if !overflow_compacted && self.compact_context(true).await {
                            overflow_compacted = true;
                            continue;
                        }
                        let msg = format!(
                            "the context no longer fits the model's window (last request: {} tokens)",
                            fmt_commas(self.meta.last_context_tokens)
                        );
                        self.meta.status = "context_full".into();
                        self.meta.finish_summary = Some(msg.clone());
                        let _ = self.save_meta();
                        let _ = self.observer.send(AgentEvent::TurnEnd {
                            status: "context_full".into(),
                            summary: msg.clone(),
                        });
                        return Err(msg);
                    }
                    let last_good = self.dir.join(".state").join("transcript.last_good.json");
                    if self.edited_pending && rejects_transcript_edit(status, code.as_deref(), &body) && last_good.is_file() {
                        if let Ok(raw) = fs::read_to_string(&last_good) {
                            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                                if let Some(arr) = val.get("items").and_then(Value::as_array).or_else(|| val.as_array()) {
                                    self.items = arr.clone();
                                    let reason = if matches!(status, Some(400 | 422)) {
                                        format!("HTTP {}", status.unwrap())
                                    } else {
                                        "stream validation".into()
                                    };
                                    let clip: String = body.chars().take(1500).collect();
                                    self.items.push(providers::note_item(
                                        self.provider,
                                        &format!(
                                            "[harness] the API rejected your edited transcript ({reason}); the last accepted transcript was restored. Error: {clip}"
                                        ),
                                    ));
                                    self.journal("transcript_revert", json!({ "error": clip }));
                                    self.edited_pending = false;
                                    let _ = self.save_transcript();
                                    let _ = self.save_meta();
                                    continue;
                                }
                            }
                        }
                    }
                    if status == Some(400) && unpaired_tool_re().is_match(&body) && providers::pair_calls(self.provider, &mut self.items, NO_RESULT) > 0 {
                        let _ = self.save_transcript();
                        continue;
                    }
                    let img_rejected = (matches!(status, Some(400 | 422)) && (image_kw_re().is_match(&body) || image_input_error(&body)))
                        || (matches!(status, None | Some(200)) && image_input_error(&body));
                    if img_rejected && providers::strip_images(self.provider, &mut self.items) > 0 {
                        let clip: String = body.chars().take(1000).collect();
                        if matches!(status, Some(400 | 422)) {
                            self.items.push(providers::note_item(
                                self.provider,
                                &format!(
                                    "[harness] the API rejected an attached image (HTTP {}), so every image attached so far was removed from your transcript. Inspect such files with bash before viewing them. Error: {clip}",
                                    status.unwrap()
                                ),
                            ));
                        }
                        self.journal("image_strip", json!({ "error": clip }));
                        let _ = self.save_transcript();
                        continue;
                    }
                    if status == Some(400) && reasoning_kw_re().is_match(&body) && providers::strip_reasoning(self.provider, &mut self.items) > 0 {
                        let clip: String = body.chars().take(1000).collect();
                        self.items.push(providers::note_item(
                            self.provider,
                            &format!(
                                "[harness] the API rejected earlier reasoning items (HTTP 400), so they were removed from your transcript. Error: {clip}"
                            ),
                        ));
                        self.journal("reasoning_strip", json!({ "error": clip }));
                        let _ = self.save_transcript();
                        continue;
                    }
                    if code.as_deref() == Some(USAGE_LIMIT_CODE) {
                        let msg = format!(
                            "Usage limit reached on your ChatGPT plan (or on Freehand's share of it). Manage usage: {}",
                            auth::USAGE_URL
                        );
                        self.meta.status = "stopped_usage_limit".into();
                        let _ = self.save_meta();
                        let _ = self.observer.send(AgentEvent::TurnEnd { status: "stopped_usage_limit".into(), summary: msg.clone() });
                        return Err(msg);
                    }
                    let msg = self.failure_text(status, code.as_deref(), &body, retried_s);
                    self.meta.status = "error".into();
                    self.meta.finish_summary = Some(msg.clone());
                    let _ = self.save_meta();
                    let _ = self.observer.send(AgentEvent::TurnEnd { status: "error".into(), summary: msg.clone() });
                    return Err(msg);
                }
            };

            if resp.refusal.is_some() {
                let category = resp
                    .refusal
                    .as_ref()
                    .and_then(|r| r.get("category"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let msg = if category.is_empty() {
                    "the model's safety classifier declined this turn; nothing from that response was kept or run".to_string()
                } else {
                    format!("the model's safety classifier declined this turn ({category}); nothing from that response was kept or run")
                };
                self.journal("refusal", json!({ "details": resp.refusal }));
                self.meta.status = "stopped_refusal".into();
                self.meta.finish_summary = Some(msg.clone());
                let _ = self.save_transcript();
                let _ = self.save_meta();
                let _ = self.observer.send(AgentEvent::TurnEnd {
                    status: "stopped_refusal".into(),
                    summary: msg.clone(),
                });
                return Err(msg);
            }

            // Drop steered messages that were already stitched into the WS response chain
            if !resp.steered_consumed.is_empty() {
                let mut q = self.inbox.lock().unwrap();
                for s in &resp.steered_consumed {
                    if let Some(pos) = q.iter().position(|(x, _)| x == s) {
                        q.remove(pos);
                    }
                    self.journal("user", json!({ "text": s, "queued": true, "steered": true }));
                    let _ = self.observer.send(AgentEvent::Delivered { text: s.clone(), steered: true });
                }
            }

            let (kept, calls, reply_text) =
                providers::digest_response(self.provider, &resp, self.cfg.keep_reasoning_items);
            if calls.is_empty() && reply_text.trim().is_empty() && resp.status != "incomplete" {
                empty_replies += 1;
                for item in kept {
                    if item.get("role").and_then(Value::as_str) == Some("user") {
                        self.items.push(item);
                    }
                }
                let _ = self.save_transcript();
                let _ = self.save_meta();
                if empty_replies >= 3 {
                    let msg = "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received".to_string();
                    self.meta.status = "error".into();
                    let _ = self.save_meta();
                    let _ = self.observer.send(AgentEvent::TurnEnd { status: "error".into(), summary: msg.clone() });
                    return Err(msg);
                }
                let _ = self.observer.send(AgentEvent::Retry {
                    attempt: empty_replies,
                    max: 2,
                    wait_s: RETRY_DELAY_S,
                    reason: "the model sent an empty reply".into(),
                });
                tokio::time::sleep(Duration::from_secs_f64(RETRY_DELAY_S)).await;
                continue;
            }
            empty_replies = 0;

            self.items.extend(kept);
            if resp.status == "incomplete" {
                let det = serde_json::to_string(&resp.incomplete_details).unwrap_or_else(|_| "null".into());
                self.notes.push(format!("[harness] the model response was cut off: {det}"));
            }
            if !reply_text.is_empty() {
                final_text = reply_text.clone();
                self.journal("assistant", json!({ "text": reply_text }));
            }

            if let Some(note) = self.reminder.record(self.cfg.progress_updates, !reply_text.is_empty()) {
                self.notes.push(note.to_string());
            }

            if calls.is_empty() && resp.status != "incomplete" {
                self.save_transcript().map_err(|e| e.to_string())?;
                self.meta.status = "replied".into();
                self.meta.summary = final_text.clone();
                let _ = self.save_meta();
                if let Some(hook) = &self.post_turn_hook {
                    hook(&self.meta.status, &final_text);
                }
                let _ = self.observer.send(AgentEvent::TurnEnd {
                    status: "replied".into(),
                    summary: final_text.clone(),
                });
                return Ok(final_text);
            }

            for (idx, call) in calls.into_iter().enumerate() {
                if self.cancel.load(Ordering::SeqCst) {
                    self.interrupted(None);
                    let _ = self.observer.send(AgentEvent::TurnEnd {
                        status: "interrupted".into(),
                        summary: "Interrupted by user".into(),
                    });
                    return Ok(final_text);
                }
                let (args, invalid) = parse_tool_call(&call);
                let out_file = self
                    .dir
                    .join("log")
                    .join("outputs")
                    .join(format!("t{:03}_c{}.txt", self.meta.turn, idx + 1));
                let _ = self.observer.send(AgentEvent::ToolStart {
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    args: args.clone(),
                    output_path: out_file.to_string_lossy().into_owned(),
                });
                self.journal("tool_call", json!({
                    "call_id": call.call_id,
                    "tool": call.name,
                    "args": serde_json::to_string(&args).unwrap_or_else(|_| "{}".into()),
                }));

                let result = if let Some(err) = invalid {
                    err
                } else {
                    self.execute_bash(&args, &out_file).await
                };
                self.meta.tool_calls += 1;
                self.items
                    .push(providers::tool_result_item(self.provider, &call.call_id, &result));
                let _ = self.observer.send(AgentEvent::ToolEnd {
                    call_id: call.call_id,
                    name: call.name,
                    args,
                    result,
                });
            }

            self.sync_transcript_edits("mid-turn");
            self.flush_notes();
            if self.cfg.status_line {
                let meter = self.status_line();
                self.items.push(providers::note_item(self.provider, &meter));
            }
            self.save_transcript().map_err(|e| e.to_string())?;
            let _ = self.save_meta();
        }
    }

    /// Waits for a command. On Anthropic it keeps the prompt cache warm meanwhile, as long as the refreshes cost less
    /// than writing the cache again.
    async fn wait_command(
        &mut self,
        mut task: tokio::task::JoinHandle<std::io::Result<win::CommandOutcome>>,
        timeout_s: u64,
    ) -> std::io::Result<win::CommandOutcome> {
        let deadline = Instant::now() + Duration::from_secs(timeout_s);
        let interval = self.cfg.cache_keepalive_s.filter(|s| *s > 0.0 && *s < 300.0);
        let rates = self
            .rates(self.meta.last_context_tokens)
            .filter(|r| 0.0 < r.cached_input && r.cached_input < r.cache_write);
        if let (Some(interval), Some(r), true) = (interval, rates, self.last_wire.is_some()) {
            let tokens = self.last_cache_tokens as f64;
            let stop_at = self.meta.cost_usd + tokens * (r.cache_write - r.cached_input);
            for _ in 0..self.cfg.cache_keepalive_max.unwrap_or(200) {
                let due = self.cache_t0 + Duration::from_secs_f64(interval);
                if due >= deadline {
                    break;
                }
                tokio::select! {
                    res = &mut task => return res.map_err(std::io::Error::other)?,
                    _ = tokio::time::sleep_until(due.into()) => {}
                }
                let after = self.meta.cost_usd + tokens * r.cached_input;
                let expired = self.cache_t0.elapsed() >= Duration::from_secs(300);
                if after >= stop_at || self.cfg.max_cost_usd.is_some_and(|b| after > b) || expired {
                    break;
                }
                self.cache_t0 = Instant::now();
                let usage = tokio::select! {
                    res = &mut task => return res.map_err(std::io::Error::other)?,
                    u = self.send_keepalive() => u,
                };
                if !self.record_keepalive(usage) {
                    break;
                }
            }
        }
        task.await.map_err(std::io::Error::other)?
    }

    async fn send_keepalive(&self) -> Result<Value, u16> {
        let wire = self.last_wire.as_ref().ok_or(0u16)?;
        let (tok, auth_mode) = self.resolve_credential(false).await.map_err(|_| 0u16)?;
        let tok = tok.ok_or(0u16)?;
        let cfg = &self.cfg;
        providers::refresh_cache(wire, &cfg.api_base, &cfg.model, cfg.accounts.as_ref(), &auth_mode, &tok).await
    }

    /// Bills a cache refresh. Returns whether another one is worth sending.
    fn record_keepalive(&mut self, usage: Result<Value, u16>) -> bool {
        let usage = match usage {
            Ok(u) => u,
            Err(status) => {
                self.keepalive_off = matches!(status, 400 | 404 | 422);
                self.journal("cache_keepalive", json!({ "ok": false, "status": status }));
                return false;
            }
        };
        let n = |v: &Value| v.as_u64().unwrap_or(0);
        let inp = n(&usage["input_tokens"]);
        let cached = n(&usage["input_tokens_details"]["cached_tokens"]);
        let written = n(&usage["input_tokens_details"]["cache_write_tokens"]);
        let out = n(&usage["output_tokens"]);
        let cost = self.rates(inp).map_or(0.0, |r| {
            inp.saturating_sub(cached + written) as f64 * r.input
                + cached as f64 * r.cached_input
                + written as f64 * r.cache_write
                + out as f64 * r.output
        });
        self.meta.input_tokens += inp;
        self.meta.cached_tokens += cached;
        self.meta.cache_write_tokens += written;
        self.meta.output_tokens += out;
        self.meta.cost_usd = ((self.meta.cost_usd + cost) * 1_000_000.0).round() / 1_000_000.0;
        // Even a partial rewrite can cost more than many reads, so a miss ends it.
        let hit = cached >= self.last_cache_tokens && written == 0 && out == 0;
        self.journal(
            "cache_keepalive",
            json!({ "ok": true, "hit": hit, "input_tokens": inp, "cached_tokens": cached,
                    "cache_write_tokens": written, "output_tokens": out, "cost_usd": cost }),
        );
        hit
    }

    async fn call_with_retry(&mut self) -> Result<NormalizedResponse, CallError> {
        let stream_limit = self.cfg.stream_max_retries.min(100);
        let req_limit = self.cfg.request_max_retries.min(100);
        let mut stream_retries = 0u32;
        let mut conn_retries = 0u32;
        let mut req_attempt = 0u32;
        let mut force_refresh = false;
        let mut refreshed_once = false;
        let mut waited_s = 0.0f64;

        let ob_tx = self.observer.clone();
        let cb: StreamCallback = Arc::new(move |sig| {
            let _ = ob_tx.send(AgentEvent::Stream(sig));
        });

        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(CallError::Cancelled);
            }
            let (token, auth_mode) = match self.resolve_credential(force_refresh).await {
                Ok(v) => v,
                Err(AuthError::NeedLogin(m)) => return Err(CallError::NeedLogin(m)),
                Err(e) => {
                    if stream_retries >= stream_limit {
                        return Err(CallError::Model {
                            status: None,
                            code: None,
                            body: e.to_string(),
                            retried_s: waited_s,
                        });
                    }
                    stream_retries += 1;
                    let wait_s = jitter_delay(stream_retries - 1);
                    waited_s += wait_s;
                    let _ = self.observer.send(AgentEvent::Retry {
                        attempt: stream_retries,
                        max: stream_limit,
                        wait_s,
                        reason: format!("sign-in refresh: {e}"),
                    });
                    self.sleep_cancelable(wait_s).await?;
                    continue;
                }
            };
            force_refresh = false;
            self.meta.auth = auth_mode.clone();
            let is_plan = auth_mode == "chatgpt";

            let params = CallParams {
                kind: self.provider,
                model: &self.cfg.model,
                api_base: &self.cfg.api_base,
                token: token.as_deref(),
                auth_mode: &auth_mode,
                is_chatgpt_plan: is_plan,
                session_id: &self.meta.session_id,
                prompt: &self.prompt,
                items: &self.items,
                tools: &self.tools,
                stream: self.cfg.stream,
                prompt_cache_key: self.cfg.prompt_cache_key,
                reasoning_effort: &self.cfg.reasoning_effort,
                reasoning_summary: self.cfg.reasoning_summary.as_deref(),
                service_tier: self.cfg.service_tier.as_deref(),
                max_output_tokens: self.cfg.max_output_tokens,
                parallel_tool_calls: self.cfg.parallel_tool_calls,
                accounts: self.cfg.accounts.as_ref(),
                send_reasoning: self.cfg.send_reasoning.as_ref(),
                request_extra: self.cfg.request_extra.as_ref(),
                stream_idle_timeout_ms: self.cfg.stream_idle_timeout_ms,
                steerable: self.steerable,
                ws_disabled: self.ws_disabled,
                on_stream: Some(cb.clone()),
                cancel: self.cancel.clone(),
                steer_rx: Some(self.steer_tx.clone()),
            };

            let (body_sent, key) = providers::request_body(&params);
            let traced = self.trace.request(&body_sent, key, self.meta.turn, auth::now_epoch());
            self.last_wire = None;
            let t0 = Instant::now();
            match providers::send_model_call(&params).await {
                Ok(resp) => {
                    if resp.transport == "http-fallback" {
                        self.ws_disabled = true;
                    }
                    let lat = t0.elapsed().as_secs_f64();
                    if let Ok(n) = traced {
                        let _ = self.trace.response(n, Ok(&resp.output), lat, auth::now_epoch());
                    }
                    for usage in &resp.earlier_usage {
                        let earlier = NormalizedResponse { usage: usage.clone(), ..resp.clone() };
                        self.apply_usage(&earlier, 0.0);
                    }
                    self.apply_usage(&resp, lat);
                    let details = &resp.usage["input_tokens_details"];
                    let cached = details["cached_tokens"].as_u64().unwrap_or(0)
                        + details["cache_write_tokens"].as_u64().unwrap_or(0);
                    if self.provider == ProviderKind::Anthropic
                        && resp.stop_reason.as_deref() == Some("tool_use")
                        && cached > 0
                        && !self.keepalive_off
                    {
                        self.last_wire = Some(body_sent);
                        self.last_cache_tokens = cached;
                        self.cache_t0 = t0;
                    }
                    return Ok(resp);
                }
                Err(ProviderError::Cancelled) => return Err(CallError::Cancelled),
                Err(err) => {
                    let lat = t0.elapsed().as_secs_f64();
                    let (status, code, body, retry_after, is_conn) = match &err {
                        ProviderError::HttpStatus { status, body, retry_after } => {
                            (Some(*status), auth::error_code(body), body.clone(), *retry_after, false)
                        }
                        ProviderError::StreamFailure { code, body, retry_after } => {
                            let wait = retry_after.or_else(|| providers::body_retry_after(body));
                            (None, code.clone(), body.clone(), wait, false)
                        }
                        ProviderError::Network(msg) => (None, None, msg.clone(), None, true),
                        other => (None, None, other.to_string(), None, false),
                    };
                    if let Ok(n) = traced {
                        let _ = self.trace.response(n, Err(&body), lat, auth::now_epoch());
                    }

                    if status == Some(StatusCode::UNAUTHORIZED.as_u16()) && matches!(auth_mode.as_str(), "chatgpt" | "google") && !refreshed_once {
                        refreshed_once = true;
                        force_refresh = true;
                        continue;
                    }
                    if code.as_deref().is_some_and(|c| NON_RETRYABLE_CODES.contains(&c))
                        || compaction::is_overflow_error(status, code.as_deref(), &body)
                    {
                        return Err(CallError::Model { status, code, body, retried_s: waited_s });
                    }
                    if let Some(st) = status {
                        let rate_limit = matches!(code.as_deref(), Some("rate_limit_exceeded" | "rate_limit_error"));
                        if st >= 500 && req_attempt < req_limit {
                            req_attempt += 1;
                            let wait_s = retry_after.unwrap_or_else(|| jitter_delay(req_attempt - 1));
                            if let Some(budget) = self.cfg.retry_budget_s {
                                if waited_s + wait_s > budget {
                                    return Err(CallError::Model { status, code, body, retried_s: waited_s });
                                }
                            }
                            waited_s += wait_s;
                            self.meta.throttle_waits += 1;
                            self.meta.throttle_wait_s += wait_s;
                            let _ = self.observer.send(AgentEvent::Retry {
                                attempt: req_attempt,
                                max: req_limit,
                                wait_s,
                                reason: format!("HTTP {st}"),
                            });
                            self.sleep_cancelable(wait_s).await?;
                            continue;
                        }
                        if !(matches!(st, 408 | 409)
                            || (st == 429 && rate_limit)
                            || ((st == 429 || st >= 500) && retry_after.is_some()))
                        {
                            return Err(CallError::Model { status, code, body, retried_s: waited_s });
                        }
                    }

                    if is_conn && certificate_problem(&body) {
                        return Err(CallError::Model { status: Some(0), code, body, retried_s: waited_s });
                    }
                    if is_conn && refused_here(&body, &self.cfg.api_base) {
                        if req_attempt + 1 < LOCAL_REFUSED_TRIES {
                            req_attempt += 1;
                            let wait_s = jitter_delay(req_attempt - 1);
                            waited_s += wait_s;
                            let _ = self.observer.send(AgentEvent::Retry {
                                attempt: req_attempt,
                                max: LOCAL_REFUSED_TRIES - 1,
                                wait_s,
                                reason: "connection refused".into(),
                            });
                            self.sleep_cancelable(wait_s).await?;
                            continue;
                        }
                        return Err(CallError::Model { status: Some(0), code, body, retried_s: waited_s });
                    }

                    if is_conn && self.cfg.unbounded_connection_retries {
                        let wait_s = (CONNECTION_RETRY_DELAY_S * 2f64.powi(conn_retries.min(4) as i32)).min(60.0);
                        if let Some(budget) = self.cfg.retry_budget_s {
                            if waited_s + wait_s > budget {
                                return Err(CallError::Model { status: Some(0), code, body, retried_s: waited_s });
                            }
                        }
                        conn_retries += 1;
                        waited_s += wait_s;
                        let _ = self.observer.send(AgentEvent::Retry {
                            attempt: conn_retries,
                            max: 0,
                            wait_s,
                            reason: "network unreachable".into(),
                        });
                        self.sleep_cancelable(wait_s).await?;
                        continue;
                    }

                    if stream_retries >= stream_limit {
                        if self.steerable && !self.ws_disabled && self.provider == ProviderKind::Responses {
                            self.ws_disabled = true;
                            stream_retries = 0;
                            let _ = self.observer.send(AgentEvent::Stream(StreamSignal::TransportFallback(
                                "Falling back from WebSockets to HTTPS transport.".into(),
                            )));
                            continue;
                        }
                        return Err(CallError::Model { status, code, body, retried_s: waited_s });
                    }

                    stream_retries += 1;
                    let wait_s = retry_after.unwrap_or_else(|| jitter_delay(stream_retries - 1));
                    if let Some(budget) = self.cfg.retry_budget_s {
                        if waited_s + wait_s > budget {
                            return Err(CallError::Model { status, code, body, retried_s: waited_s });
                        }
                    }
                    waited_s += wait_s;
                    let _ = self.observer.send(AgentEvent::Retry {
                        attempt: stream_retries,
                        max: stream_limit,
                        wait_s,
                        reason: code.unwrap_or_else(|| "transient error".into()),
                    });
                    self.sleep_cancelable(wait_s).await?;
                }
            }
        }
    }

    async fn sleep_cancelable(&self, wait_s: f64) -> Result<(), CallError> {
        let mut rem = Duration::from_secs_f64(wait_s.max(0.05));
        let step = Duration::from_millis(50);
        while !rem.is_zero() {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(CallError::Cancelled);
            }
            let d = rem.min(step);
            tokio::time::sleep(d).await;
            rem = rem.saturating_sub(d);
        }
        Ok(())
    }

    async fn execute_bash(&mut self, args: &Value, out_file: &Path) -> String {
        if let (Some(ready), Some(gate)) = (&self.snapshot_ready, &self.snapshot_gate) {
            while !ready.load(Ordering::Acquire) {
                if self.cancel.load(Ordering::SeqCst) {
                    return NO_RESULT.into();
                }
                let _ = tokio::time::timeout(Duration::from_millis(100), gate.notified()).await;
            }
        }
        let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
        if let Some(hook) = &self.pre_bash_hook {
            if let Some(blocked) = hook(cmd) {
                return format!("bash: blocked by hook: {blocked}");
            }
        }
        let timeout_s = args
            .get("timeout_s")
            .and_then(|t| t.as_f64().or_else(|| t.as_str()?.trim().parse().ok()))
            .map_or(self.cfg.bash_timeout_s, |t| t as u64)
            .clamp(1, 86_400);
        let raw_env: HashMap<String, String> = std::env::vars().collect();
        let mut env = shellenv::filter_env(&raw_env, self.cfg.shell_environment_policy.as_ref());
        env.insert(
            "FREEHAND_SESSION".into(),
            self.dir.to_string_lossy().into_owned(),
        );
        let cwd = PathBuf::from(&self.cfg.workdir);

        let (shell, script, out, cancel) =
            (self.shell.clone(), cmd.to_string(), out_file.to_path_buf(), self.cancel.clone());
        let max_chars = self.cfg.tool_output_max_chars;
        let task = tokio::task::spawn_blocking(move || {
            win::run_command_in_job(&shell, &script, &cwd, &env, timeout_s, max_chars, &out, &cancel)
        });
        match self.wait_command(task, timeout_s).await {
            Ok(outcome) => {
                self.meta.bash_calls += 1;
                if let Some(hook) = &self.post_bash_hook {
                    hook(cmd, outcome.exit_code, outcome.duration_s);
                }
                self.journal(
                    "tool_result",
                    json!({
                        "tool": "bash",
                        "exit_code": outcome.exit_code,
                        "killed": outcome.killed_by_timeout,
                        "duration_s": (outcome.duration_s * 10.0).round() / 10.0,
                        "chars": outcome.raw_output.len(),
                        "output": out_file.to_string_lossy()
                    }),
                );
                let tail = if outcome.killed_by_timeout {
                    format!("[killed after {timeout_s}s timeout]")
                } else {
                    format!("[exit {}, {:.1}s]", outcome.exit_code, outcome.duration_s)
                };
                if outcome.truncated_output.trim().is_empty() {
                    tail
                } else {
                    format!("{}\n{tail}", outcome.truncated_output.trim_end_matches('\n'))
                }
            }
            Err(e) => format!("bash: failed to spawn shell: {e}\n[exit 1, 0.0s]"),
        }
    }
}

enum CallError {
    Cancelled,
    NeedLogin(String),
    Model {
        status: Option<u16>,
        code: Option<String>,
        body: String,
        retried_s: f64,
    },
}

fn jitter_delay(attempt: u32) -> f64 {
    let jit: f64 = rand::rng().random_range(0.9..=1.1);
    (RETRY_DELAY_S * 2f64.powi(attempt.min(32) as i32) * jit).min(60.0)
}

pub fn fmt_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn agent_opens_creates_config_prompt_and_executes_native_bash() {
        let dir = tempdir().unwrap();
        let mut agent = Agent::open(dir.path()).unwrap();
        assert!(dir.path().join("config.json").is_file());
        assert!(dir.path().join("prompt.md").is_file());
        let out_file = dir.path().join("log/outputs/test.txt");
        let res = agent.execute_bash(&json!({ "command": "echo rust_agent_ok" }), &out_file).await;
        assert!(res.contains("rust_agent_ok"), "output was: {res}");
        assert!(res.contains("[exit 0"));
    }

    /// Serves one scripted reply per connection and keeps what was sent. A reply is sent as raw bytes; the last one
    /// repeats. An empty reply leaves the request unanswered.
    fn serve(replies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for (i, conn) in listener.incoming().enumerate() {
                let mut conn = conn.unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 65536];
                loop {
                    let n = conn.read(&mut buf).unwrap_or(0);
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw);
                    let want = text.split_once("\r\n\r\n").map(|(head, _)| {
                        let len = head.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
                        });
                        head.len() + 4 + len.unwrap_or(0)
                    });
                    if n == 0 || want.is_some_and(|w| raw.len() >= w) {
                        break;
                    }
                }
                log.lock().unwrap().push(String::from_utf8_lossy(&raw).into_owned());
                let reply = replies.get(i).or(replies.last()).unwrap();
                if reply.is_empty() {
                    held.push(conn);
                } else {
                    let _ = conn.write_all(reply.as_bytes());
                }
            }
        });
        (base, seen)
    }

    fn http(kind: &str, body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n{body}")
    }

    fn chat_stream(delta: Value, finish: Option<&str>) -> String {
        let chunk = json!({ "model": "m", "choices": [{ "delta": delta, "finish_reason": finish }] });
        let done = if finish.is_some() { "data: [DONE]\n\n" } else { "" };
        http("text/event-stream", &format!("data: {chunk}\n\n{done}"))
    }

    fn chat_call(name: &str, args: &str) -> String {
        let call = json!({ "index": 0, "id": "c1", "function": { "name": name, "arguments": args } });
        chat_stream(json!({ "tool_calls": [call] }), Some("tool_calls"))
    }

    fn scripted_agent(home: &Path, provider: &str, base: &str) -> Agent {
        let mut agent = Agent::open(&home.join("sessions").join("s1")).unwrap();
        agent.cfg.provider = provider.into();
        agent.provider = ProviderKind::from_name(provider);
        agent.cfg.api_base = base.into();
        agent.cfg.auth = "none".into();
        agent.cfg.workdir = home.to_string_lossy().into_owned();
        agent
    }

    #[tokio::test]
    async fn bad_tool_calls_reach_the_model_and_the_trace_rebuilds_each_request() {
        let home = tempdir().unwrap();
        let (base, seen) = serve(vec![
            chat_call("bash", "{\"command\": \"echo one"),
            chat_call("bash", "{\"cmd\": \"echo two\"}"),
            chat_call("edit_file", "{}"),
            chat_stream(json!({ "content": "done" }), Some("stop")),
        ]);
        let mut agent = scripted_agent(home.path(), providers::CHAT, &base);
        assert_eq!(agent.run_turn("go", &[]).await.unwrap(), "done");
        let transcript = serde_json::to_string(&agent.items).unwrap();
        assert!(transcript.contains("arguments are not valid JSON"));
        assert!(transcript.contains("missing or invalid argument(s) command"));
        assert!(transcript.contains("unknown tool edit_file"));
        assert_eq!(agent.meta.bash_calls, 0);

        let reader = crate::calltrace::Reader::open(&agent.dir);
        let sent = seen.lock().unwrap();
        assert_eq!(reader.requests.len(), 4);
        for (n, raw) in reader.requests.keys().zip(sent.iter()) {
            let body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(reader.body(*n).unwrap(), body);
        }
    }

    #[tokio::test]
    async fn a_cut_chat_stream_is_retried() {
        let home = tempdir().unwrap();
        let (base, seen) = serve(vec![
            chat_stream(json!({ "content": "half an ans" }), None),
            chat_stream(json!({ "content": "whole" }), Some("stop")),
        ]);
        let mut agent = scripted_agent(home.path(), providers::CHAT, &base);
        assert_eq!(agent.run_turn("go", &[]).await.unwrap(), "whole");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cancel_works_while_the_service_is_silent() {
        let home = tempdir().unwrap();
        let (base, _seen) = serve(vec![String::new()]);
        let mut agent = scripted_agent(home.path(), providers::CHAT, &base);
        let cancel = agent.cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            cancel.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        agent.run_turn("go", &[]).await.unwrap();
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_command_keeps_the_anthropic_cache_warm() {
        let home = tempdir().unwrap();
        let event = |v: Value| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap());
        let reply = |block: Value, delta: Value, stop: &str| {
            let usage = json!({ "input_tokens": 5, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 90000 });
            let text: String = [
                json!({ "type": "message_start", "message": { "model": "m", "usage": usage } }),
                json!({ "type": "content_block_start", "index": 0, "content_block": block }),
                json!({ "type": "content_block_delta", "index": 0, "delta": delta }),
                json!({ "type": "content_block_stop", "index": 0 }),
                json!({ "type": "message_delta", "delta": { "stop_reason": stop }, "usage": { "output_tokens": 3 } }),
                json!({ "type": "message_stop" }),
            ]
            .into_iter()
            .map(event)
            .collect();
            http("text/event-stream", &text)
        };
        let args = json!({ "command": "ping -n 3 127.0.0.1" }).to_string();
        let (base, seen) = serve(vec![
            reply(
                json!({ "type": "tool_use", "id": "t1", "name": "bash", "input": {} }),
                json!({ "type": "input_json_delta", "partial_json": args }),
                "tool_use",
            ),
            http("application/json", r#"{"usage":{"input_tokens":5,"cache_read_input_tokens":90000,"output_tokens":0}}"#),
            reply(json!({ "type": "text", "text": "" }), json!({ "type": "text_delta", "text": "ok" }), "end_turn"),
        ]);
        std::env::set_var("FREEHAND_TEST_KEEPALIVE_KEY", "k");
        let mut agent = scripted_agent(home.path(), providers::ANTHROPIC, &base);
        agent.cfg.model = "claude-opus-5-5".into();
        agent.cfg.auth = "api_key".into();
        agent.cfg.api_key_env = Some("FREEHAND_TEST_KEEPALIVE_KEY".into());
        agent.cfg.cache_keepalive_s = Some(0.5);
        agent.cfg.cache_keepalive_max = Some(1);
        assert_eq!(agent.run_turn("go", &[]).await.unwrap(), "ok");
        let sent = seen.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert!(sent[1].contains("\"max_tokens\":0"), "the refresh must ask for no output");
        assert_eq!(agent.meta.cached_tokens, 90_000);
    }

    #[test]
    fn a_service_key_stays_with_its_own_address() {
        let mut cfg = AgentConfig::default();
        assert_eq!(cfg.key_env(), Some("OPENAI_API_KEY"));
        cfg.api_base = "http://127.0.0.1:8000/v1".into();
        assert_eq!(cfg.key_env(), None);
        cfg.api_key_env = Some("LOCAL_KEY".into());
        assert_eq!(cfg.key_env(), Some("LOCAL_KEY"));
        cfg = AgentConfig { provider: providers::ANTHROPIC.into(), ..AgentConfig::default() };
        assert_eq!(cfg.key_env(), None, "an Anthropic config that still has OpenAI's address");
    }

    #[test]
    fn a_wrong_session_config_is_reported_and_a_partial_one_takes_defaults() {
        let cfg = AgentConfig::from_json(r#"{"model":"m","max_turns":null,"stream":null}"#).unwrap();
        assert_eq!((cfg.model.as_str(), cfg.max_turns, cfg.stream), ("m", None, true));
        assert_eq!(cfg.compaction.keep_recent_tokens, 20_000);
        assert!(AgentConfig::from_json("{\"model\": ").is_err());
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("config.json"), r#"{"model": 5}"#).unwrap();
        assert!(Agent::open(dir.path()).is_err());
    }

    #[test]
    fn a_withdrawn_message_is_not_steered_in() {
        let dir = tempdir().unwrap();
        let mut agent = Agent::open(dir.path()).unwrap();
        agent.steerable = true;
        agent.queue_message("wait".into());
        assert_eq!(agent.steer_tx.lock().unwrap().len(), 1);
        assert!(agent.unqueue_message("wait"));
        assert!(agent.steer_tx.lock().unwrap().is_empty());
    }

    #[test]
    fn pricing_and_base_model_strip_prefixes() {
        assert_eq!(base_model("gw-gpt-6-astra@team-a"), "gpt-6-astra");
        assert_eq!(base_model("anthropic/claude-sonnet-5-5:beta"), "claude-sonnet-5-5");
        assert!(lookup_pricing("claude-sonnet-5-5").is_some());
        assert!(lookup_pricing("gpt-5.6-sol").is_some());
    }

    #[test]
    fn transcript_edit_detection_preserves_tail_and_estimates_tokens() {
        let dir = tempdir().unwrap();
        let mut agent = Agent::open(dir.path()).unwrap();
        agent.meta.last_context_tokens = 1000;
        agent.items = vec![
            providers::user_item(ProviderKind::Responses, "first message with long body", &[]),
            providers::note_item(ProviderKind::Responses, "old note that should be trimmed"),
        ];
        agent.save_transcript().unwrap();
        // Simulate mid-turn appended item not yet saved to disk
        agent.items.push(providers::user_item(ProviderKind::Responses, "in-flight item", &[]));

        // Model trims item 1 on disk via bash
        let trimmed = json!({ "items": [agent.items[0]] });
        win::atomic_write_json(&agent.transcript_path(), &trimmed).unwrap();
        agent.sync_transcript_edits("mid-turn");

        assert_eq!(agent.items.len(), 2);
        assert!(agent.edited_pending);
        assert!(agent.context_est.is_some());
        assert!(agent.notes.iter().any(|n| n.contains("loaded your edited transcript.json")));
    }

    #[test]
    fn rejects_transcript_edit_handles_400_and_422_safely() {
        assert!(rejects_transcript_edit(Some(400), None, "bad request"));
        assert!(rejects_transcript_edit(
            Some(422),
            None,
            r#"{"detail":[{"loc":["input",2],"msg":"missing field"}]}"#
        ));
        assert!(rejects_transcript_edit(
            Some(422),
            None,
            "input[3].content: unknown variant"
        ));
        assert!(!rejects_transcript_edit(Some(422), None, "unrelated error"));
    }

    #[test]
    fn failure_text_formats_all_stream_http_and_tls_errors_cleanly() {
        let dir = tempdir().unwrap();
        let agent = Agent::open(dir.path()).unwrap();

        let quota = agent.failure_text(
            None,
            Some("subscription_sharing_usage_limit_exceeded"),
            r#"{"error":{"message":"Subscription sharing limit reached"}}"#,
            0.0,
        );
        assert!(quota.contains("Usage limit reached on your ChatGPT plan"));
        assert!(quota.contains("/login"));

        let tls = agent.failure_text(
            Some(0),
            None,
            "invalid peer certificate: UnknownIssuer",
            1.2,
        );
        assert!(tls.contains("SSL_CERT_FILE"));

        let nf = agent.failure_text(Some(404), None, "model does not exist", 0.0);
        assert!(nf.contains("/model"));
    }

    #[tokio::test]
    async fn a_cost_cap_stops_the_run_when_the_model_price_is_unknown() {
        let dir = tempdir().unwrap();
        let mut agent = Agent::open(dir.path()).unwrap();
        agent.cfg.max_cost_usd = Some(1.0);
        agent.meta.cost_known = false;
        // The cap is checked before any model call, so this needs no network.
        agent.run_turn("hi", &[]).await.unwrap();
        assert_eq!(agent.meta.status, "stopped_max_cost");
        assert!(agent.meta.finish_summary.unwrap().contains("unknown"));
    }
}
