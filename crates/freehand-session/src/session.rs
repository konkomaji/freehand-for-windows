//! Session CRUD, 22 service presets, gateway routing, folder trust, SKILLS discovery, and settings (`config.json`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use freehand_core::agent::{base_model, AgentConfig, SessionMeta, PROMPT_MD};
use freehand_core::auth::{now_epoch, Store};
use freehand_core::providers::{self, ProviderKind};
use freehand_core::win;

use crate::catalog;

pub const DEFAULT_MODEL: &str = "gpt-6-astra";

/// Appended to `prompt.md` when creating an interactive terminal session (never alters headless core prompt).
pub const INTERACTIVE_NOTE: &str = "\n## Interactive session\nYou are in an interactive terminal session with the user. Keep replies concise, accurate, and formatted cleanly in Markdown. Ask a clarifying question only when requirements are genuinely ambiguous.\n";

#[derive(Debug, Clone)]
pub struct ServicePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    pub api_key_env: &'static str,
    pub api_base: &'static str,
    pub default_model: &'static str,
    pub auth_mode: &'static str,
    pub deployment: bool,
}

pub fn services() -> &'static [ServicePreset] {
    &[
        ServicePreset { id: "openai", label: "OpenAI", provider: providers::RESPONSES, api_key_env: "OPENAI_API_KEY", api_base: "https://api.openai.com/v1", default_model: "gpt-6-astra", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "anthropic", label: "Anthropic", provider: providers::ANTHROPIC, api_key_env: "ANTHROPIC_API_KEY", api_base: "https://api.anthropic.com", default_model: "claude-opus-5-5", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "openrouter", label: "OpenRouter", provider: providers::CHAT, api_key_env: "OPENROUTER_API_KEY", api_base: "https://openrouter.ai/api/v1", default_model: "anthropic/claude-opus-5.5", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "aimlapi", label: "AI/ML API", provider: providers::CHAT, api_key_env: "AIMLAPI_API_KEY", api_base: "https://api.aimlapi.com/v1", default_model: "anthropic/claude-opus-5.5", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "gemini", label: "Google Gemini", provider: providers::CHAT, api_key_env: "GEMINI_API_KEY", api_base: "https://generativelanguage.googleapis.com/v1beta/openai", default_model: "gemini-4-neon", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "deepseek", label: "DeepSeek", provider: providers::CHAT, api_key_env: "DEEPSEEK_API_KEY", api_base: "https://api.deepseek.com/v1", default_model: "deepseek-v4-pro", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "kimi", label: "Moonshot Kimi", provider: providers::CHAT, api_key_env: "MOONSHOT_API_KEY", api_base: "https://api.moonshot.ai/v1", default_model: "kimi-k3.1-pro", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "kimi-cn", label: "Moonshot Kimi (CN)", provider: providers::CHAT, api_key_env: "MOONSHOT_API_KEY", api_base: "https://api.moonshot.cn/v1", default_model: "kimi-k3.1-pro", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "qwen", label: "Alibaba Qwen", provider: providers::CHAT, api_key_env: "DASHSCOPE_API_KEY", api_base: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1", default_model: "qwen3.8-max", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "qwen-cn", label: "Alibaba Qwen (CN)", provider: providers::CHAT, api_key_env: "DASHSCOPE_API_KEY", api_base: "https://dashscope.aliyuncs.com/compatible-mode/v1", default_model: "qwen3.8-max", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "zai", label: "Z.ai GLM", provider: providers::CHAT, api_key_env: "ZAI_API_KEY", api_base: "https://api.z.ai/api/paas/v4", default_model: "glm-5.3", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "zhipu", label: "Zhipu GLM (CN)", provider: providers::CHAT, api_key_env: "ZHIPU_API_KEY", api_base: "https://open.bigmodel.cn/api/paas/v4", default_model: "glm-5.3", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "minimax", label: "MiniMax", provider: providers::CHAT, api_key_env: "MINIMAX_API_KEY", api_base: "https://api.minimax.io/v1", default_model: "MiniMax-M3", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "minimax-cn", label: "MiniMax (CN)", provider: providers::CHAT, api_key_env: "MINIMAX_API_KEY", api_base: "https://api.minimax.cn/v1", default_model: "MiniMax-M3", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "xai", label: "xAI", provider: providers::CHAT, api_key_env: "XAI_API_KEY", api_base: "https://api.x.ai/v1", default_model: "grok-4.7", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "groq", label: "Groq", provider: providers::CHAT, api_key_env: "GROQ_API_KEY", api_base: "https://api.groq.com/openai/v1", default_model: "openai/gpt-oss-120b", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "mistral", label: "Mistral", provider: providers::CHAT, api_key_env: "MISTRAL_API_KEY", api_base: "https://api.mistral.ai/v1", default_model: "mistral-large-4", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "bedrock", label: "Amazon Bedrock", provider: providers::ANTHROPIC, api_key_env: "AWS_BEARER_TOKEN_BEDROCK", api_base: "https://bedrock-runtime.{region}.amazonaws.com/anthropic", default_model: "global.anthropic.claude-opus-5-5", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "bedrock-openai", label: "Bedrock (OpenAI API)", provider: providers::CHAT, api_key_env: "AWS_BEARER_TOKEN_BEDROCK", api_base: "https://bedrock-runtime.{region}.amazonaws.com/openai/v1", default_model: "openai.gpt-oss-120b-1:0", auth_mode: "api_key", deployment: false },
        ServicePreset { id: "azure", label: "Azure OpenAI", provider: providers::RESPONSES, api_key_env: "AZURE_OPENAI_API_KEY", api_base: "https://{resource}.openai.azure.com/openai/v1", default_model: DEFAULT_MODEL, auth_mode: "api_key", deployment: true },
        ServicePreset { id: "azure-claude", label: "Azure Foundry Claude", provider: providers::ANTHROPIC, api_key_env: "ANTHROPIC_FOUNDRY_API_KEY", api_base: "https://{resource}.services.ai.azure.com/anthropic", default_model: "claude-opus-5-5", auth_mode: "api_key", deployment: true },
        ServicePreset { id: "vertex", label: "Google Vertex AI", provider: providers::CHAT, api_key_env: "", api_base: "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/endpoints/openapi", default_model: "google/gemini-4-neon", auth_mode: "google", deployment: false },
        ServicePreset { id: "vertex-claude", label: "Vertex AI Claude", provider: providers::ANTHROPIC, api_key_env: "", api_base: "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global", default_model: "claude-opus-5-5", auth_mode: "google", deployment: false },
    ]
}

pub fn find_service(id: &str) -> Option<&'static ServicePreset> {
    services().iter().find(|s| s.id == id)
}

pub fn context_window(model: &str) -> Option<u64> {
    // Check synced models.json cache first
    let cache_path = win::home_dir().join("models.json");
    if let Ok(raw) = fs::read_to_string(cache_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let bare = model.rsplit('/').next().unwrap_or(model).split('@').next().unwrap_or(model);
            for cand in [model, bare] {
                if let Some(cw) = v
                    .get("models")
                    .and_then(|m| m.get(cand))
                    .and_then(|m| m.get("context_window"))
                    .and_then(Value::as_u64)
                {
                    return Some(cw);
                }
            }
        }
    }
    if let Some(caps) = catalog::bundled_metadata(model) {
        if let Some(cw) = caps.context_window {
            return Some(cw);
        }
    }
    let bm = base_model(model);
    let win = match bm.as_str() {
        "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6.1-terra" => 1_050_000,
        "gpt-6.1-sol" => 500_000,
        "gpt-6-astra" | "gpt-6-sol" | "gpt-6-luna" | "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => 272_000,
        "claude-fable-5-2" | "claude-fable-5-1" | "claude-fable-5" | "claude-opus-5-5" | "claude-opus-5"
        | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" | "claude-sonnet-4-6" | "claude-sonnet-5-5"
        | "claude-sonnet-5" | "claude-haiku-5-5" => 1_000_000,
        "claude-haiku-4-5" | "claude-sonnet-4-5" | "claude-opus-4-5" => 200_000,
        "gemini-4-neon" | "gemini-4-hydrogen" | "gemini-4-carbon" | "gemini-4-argon" | "gemini-3.8-flash"
        | "gemini-3.1-pro-preview" | "gemini-2.5-pro" | "gemini-2.5-flash" | "deepseek-v4-pro"
        | "deepseek-v4.1-flash" | "deepseek-v4-flash" | "kimi-k3.1-pro" | "kimi-k3" | "glm-5.3"
        | "glm-5.3-flash" | "minimax-m3" | "minimax-m3.1-flash" | "mistral-large-4" => 1_048_576,
        "qwen4-max" | "qwen3.8-max" | "qwen3.8-flash" => 1_000_000,
        "grok-4.7" | "grok-4.6" | "grok-4.5" => 500_000,
        "kimi-k2.7-code" | "kimi-k2.6" | "devstral-2512" => 262_144,
        "grok-4" => 256_000,
        "glm-5" | "glm-4.7" => 200_000,
        "gpt-oss-120b" => 131_072,
        "deepseek-chat" | "deepseek-reasoner" => 128_000,
        _ => return None,
    };
    Some(win)
}

pub fn settings_path() -> PathBuf {
    win::home_dir().join("config.json")
}

pub fn sessions_dir() -> PathBuf {
    win::home_dir().join("sessions")
}

pub fn read_settings() -> Result<Map<String, Value>, String> {
    let path = settings_path();
    if !path.is_file() {
        return Ok(Map::new());
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("{} cannot be read ({e})", path.display()))?;
    let val: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{} is not valid JSON ({e})", path.display()))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{} must hold a JSON object", path.display()))
}

pub fn load_settings() -> Map<String, Value> {
    read_settings().unwrap_or_default()
}

pub fn write_settings(map: &Map<String, Value>) -> Result<(), String> {
    let _lock = win::FileLock::acquire(&win::home_dir().join("config.lock"), false)
        .map_err(|e| e.to_string())?;
    win::atomic_write_json(&settings_path(), &Value::Object(map.clone())).map_err(|e| e.to_string())
}

pub fn save_setting(key: &str, value: Value) -> Result<(), String> {
    update_settings(|map| {
        map.insert(key.to_string(), value);
    })
}

/// Changes `config.json` under its lock. Fails, and leaves the file alone, when the file is not valid JSON.
pub fn update_settings(change: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    let _lock = win::FileLock::acquire(&win::home_dir().join("config.lock"), false)
        .map_err(|e| e.to_string())?;
    let mut map = read_settings()?;
    change(&mut map);
    win::atomic_write_json(&settings_path(), &Value::Object(map)).map_err(|e| e.to_string())
}

/// Normalizes Windows paths consistently (lowercase drive letter / canonical separators) for trust/project keys.
pub fn project_key(cwd: &Path) -> String {
    let abs = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let s = abs.to_string_lossy().into_owned();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped.to_string()
}

/// The folder a trust decision is recorded for: the repository `cwd` is in, or `cwd` itself.
fn trust_key(cwd: &Path) -> String {
    project_key(&git_root(cwd).unwrap_or_else(|| cwd.to_path_buf()))
}

pub fn trust(cwd: &Path) -> Option<bool> {
    trust_in(&load_settings(), &[project_key(cwd), trust_key(cwd)])
}

/// The decision for the first of `keys` that has one. Both forms are read: the original's `"trusted"` and the
/// `{"trusted": true}` this port wrote up to 0.1.5. NTFS paths ignore case.
fn trust_in(settings: &Map<String, Value>, keys: &[String]) -> Option<bool> {
    let projects = settings.get("projects")?.as_object()?;
    keys.iter().find_map(|key| {
        projects.iter().filter(|(k, _)| k.eq_ignore_ascii_case(key)).find_map(|(_, v)| match v.as_str() {
            Some("trusted") => Some(true),
            Some("untrusted") => Some(false),
            _ => v.get("trusted")?.as_bool(),
        })
    })
}

pub fn set_trust(cwd: &Path, trusted: bool) -> Result<(), String> {
    let (folder, key) = (project_key(cwd), trust_key(cwd));
    update_settings(|map| {
        let mut projects = map.get("projects").and_then(Value::as_object).cloned().unwrap_or_default();
        // An older decision for the subfolder itself would otherwise win over this one.
        projects.retain(|k, _| !k.eq_ignore_ascii_case(&folder) && !k.eq_ignore_ascii_case(&key));
        projects.insert(key, json!(if trusted { "trusted" } else { "untrusted" }));
        map.insert("projects".into(), Value::Object(projects));
    })
}

/// Safely finds git top-level root without executing `.git/config` hooks or fsmonitor commands.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!raw.is_empty()).then(|| PathBuf::from(raw))
}

/// Drops a leading UTF-8 byte-order mark; Windows editors add one, and `trim()` does not treat it as whitespace.
pub fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

pub fn front_matter(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let text = strip_bom(text);
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return out;
    }
    for line in lines.iter().skip(1) {
        if line.trim() == "---" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            out.insert(
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').trim_matches('\'').to_string(),
            );
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub path: String,
    pub disable_model_invocation: bool,
}

/// Discovers `SKILL.md` skills from `~/.freehand/skills`, `~/.agents/skills`, and trusted project directories.
pub fn skills(cwd: &Path, project: bool) -> Vec<SkillInfo> {
    let mut roots = vec![win::home_dir().join("skills")];
    if let Some(h) = dirs::home_dir() {
        roots.push(h.join(".agents").join("skills"));
    }
    if project {
        if let Some(root) = git_root(cwd) {
            if root != cwd {
                roots.push(root.join(".freehand").join("skills"));
                roots.push(root.join(".agents").join("skills"));
            }
        }
        roots.push(cwd.join(".freehand").join("skills"));
        roots.push(cwd.join(".agents").join("skills"));
    }

    let mut found: BTreeMap<String, SkillInfo> = BTreeMap::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(&root) else { continue };
        for entry in rd.flatten() {
            let p = entry.path().join("SKILL.md");
            if !p.is_file() {
                continue;
            }
            let Ok(text) = fs::read_to_string(&p) else { continue };
            let fm = front_matter(&text);
            let name = fm
                .get("name")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());
            let description = fm.get("description").cloned().unwrap_or_default();
            let disabled = fm
                .get("disable-model-invocation")
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            found.insert(
                name.clone(),
                SkillInfo {
                    name,
                    description,
                    path: p.to_string_lossy().into_owned(),
                    disable_model_invocation: disabled,
                },
            );
        }
    }
    found.into_values().collect()
}

pub fn user_instructions_file() -> Option<PathBuf> {
    let p = win::home_dir().join("AGENTS.md");
    p.is_file().then_some(p)
}

fn git_branch(cwd: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let b = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!b.is_empty()).then_some(b)
}

/// Every MCP server a session in `cwd` can use, by name: `mcp_servers` in `config.json`, then `mcp.json` in the home
/// folder, then `.freehand/mcp.json` of a trusted project (`project`), then the servers an ACP client gave the session
/// this process runs in. A later one replaces an earlier one of the same name.
pub fn mcp_servers(cwd: &Path, project: bool) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    let mut add = |servers: Option<&Value>| {
        for (name, spec) in servers.and_then(Value::as_object).into_iter().flatten() {
            if spec["url"].is_string() || spec["command"].is_string() {
                out.insert(name.clone(), spec.clone());
            }
        }
    };
    add(load_settings().get("mcp_servers"));
    let mut files = vec![win::home_dir().join("mcp.json")];
    if project {
        files.extend(git_root(cwd).filter(|root| root != cwd).map(|root| root.join(".freehand").join("mcp.json")));
        files.push(cwd.join(".freehand").join("mcp.json"));
    }
    files.extend(std::env::var_os("FREEHAND_SESSION").map(|dir| PathBuf::from(dir).join("mcp.json")));
    for path in files {
        let Ok(raw) = fs::read_to_string(&path) else { continue };
        let Ok(val) = serde_json::from_str::<Value>(strip_bom(&raw)) else { continue };
        add(val.get("mcpServers").or_else(|| val.get("servers")).or(Some(&val)));
    }
    out
}

/// How bash calls this program: by name when it is installed, else by its full path.
fn freehand_command() -> String {
    if win::which_in_path("freehand.exe").is_some() {
        return "freehand".into();
    }
    std::env::current_exe()
        .map(|p| format!("\"{}\"", p.to_string_lossy().replace('\\', "/")))
        .unwrap_or_else(|_| "freehand".into())
}

/// Builds the structured XML `<context>` prepended to the first user message in a session.
pub fn context_block(cwd: &Path, project: bool) -> String {
    let names: Vec<String> = mcp_servers(cwd, project).into_keys().collect();
    context_block_with_mcp(cwd, project, &names)
}

pub fn context_block_with_mcp(cwd: &Path, project: bool, mcp_servers: &[String]) -> String {
    let mut sections = Vec::new();
    let shell = win::resolve_shell();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut env_lines = vec![
        format!("cwd: {}", project_key(cwd)),
        format!("os: {} ({})", std::env::consts::OS, std::env::consts::ARCH),
        format!("shell: {}", shell.executable.display()),
        format!("date: {today}"),
    ];
    if let Some(root) = git_root(cwd) {
        let branch = git_branch(cwd).unwrap_or_else(|| "HEAD".into());
        env_lines.push(format!("git_root: {}", root.display()));
        env_lines.push(format!("git_branch: {branch}"));
    }
    sections.push(format!("<environment>\n{}\n</environment>", env_lines.join("\n")));

    if let Some(user_md) = user_instructions_file() {
        if let Ok(txt) = fs::read_to_string(&user_md) {
            if !txt.trim().is_empty() {
                sections.push(format!(
                    "<user_instructions path=\"{}\">\n{}\n</user_instructions>",
                    user_md.display(),
                    txt.trim()
                ));
            }
        }
    }
    if project {
        let mut bases = Vec::new();
        if let Some(root) = git_root(cwd) {
            bases.push(root);
        }
        if !bases.iter().any(|b| b == cwd) {
            bases.push(cwd.to_path_buf());
        }
        for base in bases {
            for name in ["AGENTS.md", "CLAUDE.md"] {
                let p = base.join(name);
                if p.is_file() {
                    if let Ok(txt) = fs::read_to_string(&p) {
                        if !txt.trim().is_empty() {
                            sections.push(format!(
                                "<project_instructions path=\"{}\">\n{}\n</project_instructions>",
                                p.display(),
                                txt.trim()
                            ));
                            break;
                        }
                    }
                }
            }
        }
    }
    let sk: Vec<SkillInfo> = skills(cwd, project)
        .into_iter()
        .filter(|s| !s.disable_model_invocation)
        .collect();
    if !sk.is_empty() {
        let lines: Vec<String> = sk
            .iter()
            .map(|s| format!("<skill name=\"{}\" path=\"{}\">{}</skill>", s.name, s.path, s.description))
            .collect();
        sections.push(format!("<skills>\n{}\n</skills>", lines.join("\n")));
    }
    if !mcp_servers.is_empty() {
        let lines: Vec<String> = mcp_servers.iter().map(|name| format!("- {name}")).collect();
        let command = format!("{} mcp", freehand_command());
        sections.push(format!(
            "<mcp_servers>\nMCP servers the person has set up, reached from bash: `{command} tools <server>` lists a \
             server's tools, `{command} tools <server> <tool>` shows one with its input schema, and \
             `{command} call <server> <tool> '<JSON arguments>'` calls it.\n{}\n</mcp_servers>",
            lines.join("\n")
        ));
    }
    format!("<context>\n{}\n</context>\n\n", sections.join("\n"))
}

pub fn gateway_route(model: &str, gateway: &Value) -> Option<(String, String, Option<String>)> {
    let obj = gateway.as_object()?;
    let active_account = obj.get("active_account").and_then(Value::as_str);
    let account_obj = active_account.and_then(|acc| {
        obj.get("accounts")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|a| a.get("id").and_then(Value::as_str) == Some(acc))
                    .and_then(Value::as_object)
            })
    });
    let base_openai = account_obj
        .and_then(|a| a.get("api_base"))
        .or_else(|| obj.get("api_base"))
        .and_then(Value::as_str)?;
    let base_anthropic = account_obj
        .and_then(|a| a.get("anthropic_api_base"))
        .or_else(|| obj.get("anthropic_api_base"))
        .and_then(Value::as_str);
    let key_env = account_obj
        .and_then(|a| a.get("api_key_env"))
        .or_else(|| obj.get("api_key_env"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let low = model.to_ascii_lowercase();
    let (provider, base) = if low.contains("claude-") {
        (
            providers::ANTHROPIC.to_string(),
            base_anthropic.unwrap_or(base_openai).to_string(),
        )
    } else if low.contains("gemini-") {
        (providers::CHAT.to_string(), base_openai.to_string())
    } else {
        (providers::RESPONSES.to_string(), base_openai.to_string())
    };
    Some((provider, base, key_env))
}

#[derive(Debug, Clone)]
pub struct ModelChanges {
    pub context_window: Option<u64>,
    pub fitted_effort: String,
    pub supports_images: Option<bool>,
}

pub fn model_changes(model: &str, api_base: &str, current_effort: &str) -> ModelChanges {
    let cw = context_window(model);
    let fitted = catalog::fit_effort(api_base, model, current_effort);
    let supports_images = catalog::bundled_metadata(model).and_then(|m| m.supports_images);
    ModelChanges {
        context_window: cw,
        fitted_effort: fitted,
        supports_images,
    }
}

pub fn new_config(cwd: Option<&Path>, interactive: bool) -> AgentConfig {
    config_from_settings(&load_settings(), cwd, interactive)
}

/// The settings of `config.json` that a new session takes over as they are.
const SESSION_SETTINGS: &[&str] = &[
    "model",
    "provider",
    "api_base",
    "api_key_env",
    "auth",
    "accounts",
    "reasoning_effort",
    "reasoning_summary",
    "progress_updates",
    "max_turns",
    "max_cost_usd",
    "pricing_per_token",
    "bash_timeout_s",
    "tool_output_max_chars",
    "image_max_bytes",
    "context_window",
    "max_output_tokens",
    "service_tier",
    "request_extra",
    "send_reasoning",
    "compaction",
    "shell_environment_policy",
    "retry_budget_s",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "cache_keepalive_s",
    "cache_keepalive_max",
    "mid_turn_steering",
];

/// The settings that belong to the configured provider, so not to another one chosen for one session.
const PROVIDER_SETTINGS: &[&str] = &[
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "accounts",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "service_tier",
    "pricing_per_token",
    "gateway",
];

/// Puts `settings` on `cfg` one by one, and returns the names of those with a value that cannot be used.
fn apply_settings(cfg: &mut AgentConfig, settings: &Map<String, Value>) -> Vec<String> {
    let mut bad = Vec::new();
    let mut current = serde_json::to_value(&*cfg).unwrap_or_default();
    for key in SESSION_SETTINGS {
        let Some(val) = settings.get(*key).filter(|v| !v.is_null()) else { continue };
        let usable = match *key {
            "max_turns" => val.as_u64().is_some_and(|n| n > 0),
            "max_cost_usd" => val.as_f64().is_some_and(|n| n > 0.0),
            _ => true,
        };
        let before = std::mem::replace(&mut current[*key], val.clone());
        match serde_json::from_value(current.clone()) {
            Ok(next) if usable => *cfg = next,
            _ => {
                current[*key] = before;
                bad.push((*key).to_string());
            }
        }
    }
    bad
}

/// The settings in `config.json` whose value a session ignores because it cannot be used.
pub fn unusable_settings(settings: &Map<String, Value>) -> Vec<String> {
    apply_settings(&mut AgentConfig::default(), settings)
}

/// A new session's config from the person's settings.
pub fn config_from_settings(settings: &Map<String, Value>, cwd: Option<&Path>, interactive: bool) -> AgentConfig {
    let mut cfg = AgentConfig::default();
    if interactive {
        cfg.progress_updates = true;
        cfg.max_turns = None; // the person can interrupt at any time
        cfg.reasoning_summary = Some("auto".into());
    }
    let named = |k: &str| settings.get(k).is_some_and(|v| !v.is_null());
    if let Some(p) = settings.get("provider").and_then(Value::as_str) {
        let prov = ProviderKind::from_name(p);
        cfg.api_base = prov.default_api_base().into();
        if prov == ProviderKind::Anthropic {
            cfg.model = "claude-opus-5-5".into();
        }
    }
    apply_settings(&mut cfg, settings);
    if let Some(dir) = cwd {
        cfg.workdir = dir.to_string_lossy().into_owned();
        cfg.project_instructions = Some(trust(dir) == Some(true));
    }
    if let Some(gw) = settings.get("gateway").filter(|v| !v.is_null()) {
        cfg.gateway = Some(gw.clone());
        if let Some((prov, base, kenv)) = gateway_route(&cfg.model, gw) {
            cfg.provider = prov;
            cfg.api_base = base;
            if kenv.is_some() {
                cfg.api_key_env = kenv;
            }
        }
    }
    if let Some(cid) = settings.get("active_connection").and_then(Value::as_str) {
        cfg.connection_id = Some(cid.to_string());
    }
    if !named("context_window") {
        cfg.context_window = context_window(&cfg.model);
    }
    cfg
}

/// A new session's config when some settings are given for this session only, such as `-m` or `--provider`.
fn config_with_overrides(
    mut settings: Map<String, Value>,
    cwd: Option<&Path>,
    interactive: bool,
    overrides: &Map<String, Value>,
) -> AgentConfig {
    if let Some(p) = overrides.get("provider").and_then(Value::as_str) {
        settings.remove("gateway");
        if settings.get("provider").and_then(Value::as_str).unwrap_or(providers::RESPONSES) != p {
            settings.retain(|k, _| !PROVIDER_SETTINGS.contains(&k.as_str()));
        }
    }
    if overrides.contains_key("model") {
        settings.remove("context_window"); // it was set for the other model
    }
    settings.extend(overrides.clone());
    config_from_settings(&settings, cwd, interactive)
}

pub fn credentials_problem(cfg: &AgentConfig) -> Option<String> {
    if cfg.auth == "none" || cfg.gateway.is_some() {
        return None;
    }
    let store = Store::default();
    if cfg.plan_signs(&store) {
        return if store.has_login() {
            None
        } else {
            Some("Not signed in with ChatGPT".into())
        };
    }
    if cfg.auth == "google" {
        return if freehand_core::auth::google_credentials_file().is_some() {
            None
        } else {
            Some("Not signed in to Google Cloud (`gcloud auth application-default login`)".into())
        };
    }
    if let Some(env) = cfg.key_env() {
        if store.resolve_api_key(env).is_some() {
            return None;
        }
        return Some(format!("Missing API key ({env}); use `/login` (or `freehand login` from shell)"));
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub path: PathBuf,
    pub cwd: Option<String>,
    pub title: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub interactive: bool,
    pub pinned: bool,
    pub archived: bool,
    pub model: String,
    pub provider: String,
    pub model_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub status: String,
}

fn new_session_id() -> String {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut rnd = [0u8; 3];
    rand::Rng::fill_bytes(&mut rand::rng(), &mut rnd);
    format!("{stamp}-{}", hex::encode(rnd))
}

pub fn create(
    cwd: Option<&Path>,
    interactive: bool,
    overrides: Option<&Map<String, Value>>,
    worktree: Option<Value>,
) -> std::io::Result<PathBuf> {
    let root = sessions_dir();
    fs::create_dir_all(&root)?;
    let id = new_session_id();
    let dir = root.join(&id);
    fs::create_dir_all(&dir)?;
    fs::create_dir_all(dir.join(".state"))?;
    fs::create_dir_all(dir.join("log").join("outputs"))?;

    let none = Map::new();
    let overrides = overrides.unwrap_or(&none);
    let cfg = config_with_overrides(load_settings(), cwd, interactive, overrides);
    let mut cfg_val = serde_json::to_value(cfg).unwrap();
    for (k, v) in overrides {
        cfg_val[k.as_str()] = v.clone();
    }
    win::atomic_write_json(&dir.join("config.json"), &cfg_val)?;

    let cwd_str = cwd.map(project_key);
    let mut info = json!({
        "id": id,
        "cwd": cwd_str,
        "title": "",
        "created_at": now_epoch(),
        "interactive": interactive,
        "pinned": false,
        "archived": false,
    });
    if let Some(wt) = worktree {
        info["worktree"] = wt;
    }
    win::atomic_write_json(&dir.join(".state").join("info.json"), &info)?;
    win::atomic_write_json(&dir.join("session.json"), &info)?;
    let prompt_txt = if interactive {
        format!("{PROMPT_MD}{INTERACTIVE_NOTE}")
    } else {
        PROMPT_MD.to_string()
    };
    win::atomic_write(&dir.join("prompt.md"), prompt_txt.as_bytes())?;
    win::atomic_write_json(&dir.join("transcript.json"), &json!({"items": []}))?;
    Ok(dir)
}

pub fn read_info_file(session_dir: &Path) -> Value {
    let p = session_dir.join(".state").join("info.json");
    let alt = session_dir.join("session.json");
    fs::read_to_string(&p)
        .or_else(|_| fs::read_to_string(&alt))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

pub fn info(session_dir: &Path) -> SessionInfo {
    let info_v = read_info_file(session_dir);
    let cfg_v: Value = fs::read_to_string(session_dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    let meta: SessionMeta = fs::read_to_string(session_dir.join(".state").join("meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let updated = fs::metadata(session_dir.join(".state").join("meta.json"))
        .or_else(|_| fs::metadata(session_dir.join("transcript.json")))
        .or_else(|_| fs::metadata(session_dir))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or_else(now_epoch);

    let mut title = info_v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if title.is_empty() {
        title = fallback_title(session_dir);
    }

    SessionInfo {
        id: session_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: session_dir.to_path_buf(),
        cwd: info_v
            .get("cwd")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| cfg_v.get("workdir").and_then(Value::as_str).map(ToOwned::to_owned)),
        title,
        created_at: info_v.get("created_at").and_then(Value::as_f64).unwrap_or(updated),
        updated_at: updated,
        interactive: info_v.get("interactive").and_then(Value::as_bool).unwrap_or(true),
        pinned: info_v.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        archived: info_v.get("archived").and_then(Value::as_bool).unwrap_or(false),
        model: cfg_v
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_MODEL)
            .to_string(),
        provider: cfg_v
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(providers::RESPONSES)
            .to_string(),
        model_calls: meta.model_calls,
        input_tokens: meta.input_tokens,
        cached_tokens: meta.cached_tokens,
        output_tokens: meta.output_tokens,
        cost_usd: meta.cost_usd,
        status: meta.status,
    }
}

fn fallback_title(session_dir: &Path) -> String {
    let Ok(raw) = fs::read_to_string(session_dir.join("transcript.json")) else {
        return String::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return String::new();
    };
    let arr = val
        .as_array()
        .or_else(|| val.get("items").and_then(Value::as_array));
    for item in arr.into_iter().flatten() {
        if item.get("role").and_then(Value::as_str) == Some("user") {
            let txt = freehand_core::compaction::text_of_content(item.get("content"));
            let clean = crate::export::user_text(&txt);
            if !clean.is_empty() && !clean.starts_with("[harness]") {
                let first = clean.lines().next().unwrap_or(clean).trim();
                return first.chars().take(80).collect();
            }
        }
    }
    String::new()
}

pub fn all_sessions() -> Vec<SessionInfo> {
    let root = sessions_dir();
    let Ok(rd) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut list: Vec<SessionInfo> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| info(&e.path()))
        .collect();
    list.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
    list
}

pub fn for_cwd(cwd: &Path) -> Vec<SessionInfo> {
    let key = project_key(cwd);
    all_sessions()
        .into_iter()
        .filter(|s| {
            s.cwd
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&key))
        })
        .collect()
}

/// Whether `id` can be the name of a session folder. Ids come from command lines and from the browser, so a path, `..`
/// or an empty one must never reach the file system.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && !id.ends_with('.')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The session with this id, or the only one whose id starts with it.
pub fn find_session(id_or_prefix: &str) -> Result<PathBuf, String> {
    if !valid_session_id(id_or_prefix) {
        return Err(format!("{id_or_prefix:?} is not a session id"));
    }
    let exact = sessions_dir().join(id_or_prefix);
    if exact.is_dir() {
        return Ok(exact);
    }
    let names = fs::read_dir(sessions_dir()).into_iter().flatten().flatten().filter(|e| e.path().is_dir());
    let found: Vec<PathBuf> =
        names.filter(|e| e.file_name().to_string_lossy().starts_with(id_or_prefix)).map(|e| e.path()).collect();
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!("Session {id_or_prefix:?} not found")),
        many => Err(format!("{} sessions start with {id_or_prefix:?}; give more of the id", many.len())),
    }
}

pub fn resolve_session(id_or_prefix: &str) -> Option<PathBuf> {
    find_session(id_or_prefix).ok()
}

/// Removes a session folder (usually one in the trash) and its call trace for good.
pub fn delete_forever(session_dir: &Path) -> std::io::Result<()> {
    let id = read_info_file(session_dir)["id"].as_str().unwrap_or("").to_string();
    fs::remove_dir_all(session_dir)?;
    if valid_session_id(&id) && !sessions_dir().join(&id).exists() {
        let _ = fs::remove_dir_all(freehand_core::calltrace::trace_dir(&sessions_dir().join(&id)));
    }
    Ok(())
}

/// The trashed sessions that were deleted more than `days` days ago.
pub fn expired_trash(days: u64) -> Vec<PathBuf> {
    let age = std::time::Duration::from_secs(days * 86_400);
    let old = |p: &Path| {
        // The mark is written when the session is deleted; the folder's own time is that of its last file change.
        fs::metadata(p.join(".state").join("trashed_at"))
            .or_else(|_| fs::metadata(p))
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|e| e > age))
    };
    let entries = fs::read_dir(win::home_dir().join("trash")).into_iter().flatten().flatten();
    entries.map(|e| e.path()).filter(|p| p.is_dir() && old(p)).collect()
}

pub fn set_title(session_dir: &Path, title: &str) -> std::io::Result<()> {
    let mut info_v = read_info_file(session_dir);
    if let Some(obj) = info_v.as_object_mut() {
        obj.insert("title".into(), json!(title));
    }
    win::atomic_write_json(&session_dir.join(".state").join("info.json"), &info_v)?;
    let _ = win::atomic_write_json(&session_dir.join("session.json"), &info_v);
    Ok(())
}

pub fn set_flag(session_dir: &Path, name: &str, on: bool) -> std::io::Result<()> {
    let mut info_v = read_info_file(session_dir);
    if let Some(obj) = info_v.as_object_mut() {
        obj.insert(name.into(), json!(on));
    }
    win::atomic_write_json(&session_dir.join(".state").join("info.json"), &info_v)?;
    let _ = win::atomic_write_json(&session_dir.join("session.json"), &info_v);
    Ok(())
}

pub fn fork(source_dir: &Path, items: Option<&[Value]>, messages: Option<&[Value]>) -> std::io::Result<PathBuf> {
    let src_info = read_info_file(source_dir);
    let cwd = src_info
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let interactive = src_info.get("interactive").and_then(Value::as_bool).unwrap_or(true);
    let new_dir = create(cwd.as_deref(), interactive, None, None)?;
    if source_dir.join("config.json").is_file() {
        fs::copy(source_dir.join("config.json"), new_dir.join("config.json"))?;
    }
    if source_dir.join("prompt.md").is_file() {
        fs::copy(source_dir.join("prompt.md"), new_dir.join("prompt.md"))?;
    }
    if let Some(it) = items {
        win::atomic_write_json(&new_dir.join("transcript.json"), &json!({"items": it}))?;
    } else if source_dir.join("transcript.json").is_file() {
        fs::copy(source_dir.join("transcript.json"), new_dir.join("transcript.json"))?;
    }
    if let Some(msgs) = messages {
        win::atomic_write_json(&new_dir.join("messages.json"), &Value::Array(msgs.to_vec()))?;
    } else if source_dir.join("messages.json").is_file() {
        fs::copy(source_dir.join("messages.json"), new_dir.join("messages.json"))?;
    }
    Ok(new_dir)
}

pub fn trash(session_dir: &Path) -> std::io::Result<PathBuf> {
    let _lock = win::FileLock::acquire(&session_dir.join(".state").join("session.lock"), true).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!("session is currently active in another process ({e})"),
        )
    })?;
    let trash_root = win::home_dir().join("trash");
    fs::create_dir_all(&trash_root)?;
    let name = session_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session".into());
    let mut dst = trash_root.join(&name);
    if dst.exists() {
        dst = trash_root.join(format!("{name}-{}", now_epoch() as u64));
    }
    win::atomic_write(&session_dir.join(".state").join("trashed_at"), b"1")?;
    drop(_lock);
    fs::rename(session_dir, &dst)?;
    Ok(dst)
}

/// Downloads `https://models.dev/api.json`, normalizes capabilities & efforts, and caches `$FREEHAND_HOME/models.json`.
pub async fn sync_models_catalog() -> Result<usize, String> {
    let client = freehand_core::auth::build_http_client(std::time::Duration::from_secs(30))
        .map_err(|e| e.to_string())?;
    let resp = client
        .get("https://models.dev/api.json")
        .send()
        .await
        .map_err(|e| format!("Failed to reach models.dev: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("models.dev returned HTTP {}", resp.status()));
    }
    let raw: Value = resp.json().await.map_err(|e| format!("Invalid JSON from models.dev: {e}"))?;
    let mut models_out = Map::new();
    let mut efforts_out = Map::new();
    if let Some(providers_obj) = raw.as_object() {
        for (prov_id, prov_val) in providers_obj {
            let Some(models_obj) = prov_val.get("models").and_then(Value::as_object) else {
                continue;
            };
            let mut prov_efforts = Map::new();
            for (model_id, mval) in models_obj {
                let Some(mobj) = mval.as_object() else {
                    continue;
                };
                let limit = mobj.get("limit").and_then(Value::as_object);
                let cw = limit.and_then(|l| l.get("context")).and_then(Value::as_u64);
                let out_tok = limit.and_then(|l| l.get("output")).and_then(Value::as_u64);
                let reasoning = mobj.get("reasoning").and_then(Value::as_bool);
                let interleaved = mobj.get("interleaved").cloned();
                let modalities = mobj
                    .get("modalities")
                    .and_then(|m| m.get("input"))
                    .cloned();
                let mut cap = Map::new();
                if let Some(c) = cw {
                    cap.insert("context_window".into(), json!(c));
                }
                if let Some(o) = out_tok {
                    cap.insert("max_output_tokens".into(), json!(o));
                }
                if let Some(r) = reasoning {
                    cap.insert("reasoning".into(), json!(r));
                }
                if let Some(mod_in) = modalities {
                    cap.insert("input_modalities".into(), mod_in);
                }
                if let Some(inter) = interleaved {
                    if let Some(eff_str) = inter.as_str() {
                        prov_efforts.insert(model_id.clone(), json!(eff_str));
                    }
                }
                models_out.insert(model_id.clone(), Value::Object(cap));
            }
            if !prov_efforts.is_empty() {
                efforts_out.insert(prov_id.clone(), Value::Object(prov_efforts));
            }
        }
    }
    let count = models_out.len();
    let payload = json!({
        "synced_at": now_epoch(),
        "models": models_out,
        "efforts": efforts_out,
    });
    win::atomic_write_json(&win::home_dir().join("models.json"), &payload).map_err(|e| e.to_string())?;
    Ok(count)
}

/// Generates a short (3-6 word) session title once if `title` is still empty.
pub async fn auto_title(session_dir: &Path, cfg: &AgentConfig, user_text: &str, assistant_text: &str) -> Option<String> {
    let cur = read_info_file(session_dir);
    if cur
        .get("title")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.trim().is_empty())
    {
        return None;
    }
    if user_text.trim().is_empty() {
        return None;
    }
    let store = Store::default();
    let prov = ProviderKind::from_name(&cfg.provider);
    let (token, auth_mode) = cfg.credential(&store, false).await.ok()?;
    let is_chatgpt = auth_mode == "chatgpt";
    let sid = session_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("title");
    let u_snip: String = user_text.chars().take(600).collect();
    let a_snip: String = assistant_text.chars().take(400).collect();
    let prompt = format!(
        "Write a concise 3 to 6 word title (no quotes, no trailing punctuation) summarizing this coding session.\n\nUser: {u_snip}\nAssistant: {a_snip}"
    );
    let items = vec![providers::user_item(prov, &prompt, &[])];
    let params = providers::CallParams {
        kind: prov,
        model: &cfg.model,
        api_base: &cfg.api_base,
        token: token.as_deref(),
        auth_mode: &auth_mode,
        is_chatgpt_plan: is_chatgpt,
        session_id: sid,
        prompt: "You generate very short session titles (3-6 words, plain text, no quotes).",
        items: &items,
        tools: &[],
        stream: false,
        prompt_cache_key: false,
        reasoning_effort: "low",
        reasoning_summary: None,
        service_tier: None,
        max_output_tokens: Some(40),
        parallel_tool_calls: false,
        accounts: cfg.accounts.as_ref(),
        send_reasoning: None,
        request_extra: None,
        stream_idle_timeout_ms: cfg.stream_idle_timeout_ms,
        steerable: false,
        ws_disabled: true,
        on_stream: None,
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        steer_rx: None,
    };
    let resp = providers::send_model_call(&params).await.ok()?;
    let raw_text: String = resp
        .output
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let t = freehand_core::compaction::text_of_content(item.get("content"));
                    if !t.is_empty() {
                        Some(t)
                    } else {
                        item.get("text").and_then(Value::as_str).map(ToOwned::to_owned)
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let raw_title = raw_text.trim().trim_matches('"').trim_matches('\'').trim();
    let clean: String = raw_title
        .lines()
        .next()
        .unwrap_or(raw_title)
        .trim_end_matches('.')
        .chars()
        .take(80)
        .collect();
    if clean.is_empty() {
        return None;
    }
    let _ = set_title(session_dir, &clean);
    Some(clean)
}

pub fn export_markdown(session_dir: &Path) -> String {
    let meta = info(session_dir);
    let mut out = format!("# {}\n\n", if meta.title.is_empty() { &meta.id } else { &meta.title });
    for e in crate::export::timeline(session_dir) {
        match e.get("kind").and_then(Value::as_str).unwrap_or("") {
            "user" => {
                out.push_str("## User\n\n");
                out.push_str(e.get("text").and_then(Value::as_str).unwrap_or(""));
                out.push_str("\n\n");
            }
            "assistant" => {
                out.push_str("## Assistant\n\n");
                out.push_str(e.get("text").and_then(Value::as_str).unwrap_or(""));
                out.push_str("\n\n");
            }
            "bash" => {
                let cmd = e
                    .get("args")
                    .and_then(|a| a.get("command"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                out.push_str(&format!("```bash\n$ {cmd}\n```\n\n"));
            }
            _ => {}
        }
    }
    out
}

pub fn repo_id(cwd: &Path) -> String {
    let mut h = Sha256::new();
    h.update(project_key(cwd).as_bytes());
    hex::encode(h.finalize())[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_and_gateway_routing_match_upstream() {
        assert!(find_service("azure-claude").is_some());
        assert_eq!(find_service("deepseek").unwrap().provider, providers::CHAT);
        let gw = json!({
            "api_base": "https://gw.local/v1",
            "anthropic_api_base": "https://gw.local/anthropic",
            "api_key_env": "GW_KEY"
        });
        let r_claude = gateway_route("claude-opus-5-5", &gw).unwrap();
        assert_eq!(r_claude.0, providers::ANTHROPIC);
        assert_eq!(r_claude.1, "https://gw.local/anthropic");
        assert_eq!(gateway_route("gemini-4-neon", &gw).unwrap().0, providers::CHAT);
        assert_eq!(gateway_route("gpt-6-astra", &gw).unwrap().0, providers::RESPONSES);

        let dir = tempfile::tempdir().unwrap();
        let xml = context_block(dir.path(), false);
        assert!(xml.starts_with("<context>\n<environment>"));
        assert!(xml.contains("</environment>"));
        assert!(xml.trim_end().ends_with("</context>"));
    }

    #[test]
    fn front_matter_survives_a_utf8_bom() {
        let text = "\u{feff}---\nname: demo\ndescription: A skill\n---\nbody";
        let fm = front_matter(text);
        assert_eq!(fm.get("name").map(String::as_str), Some("demo"));
        assert_eq!(fm.get("description").map(String::as_str), Some("A skill"));
        assert_eq!(strip_bom("plain"), "plain");
    }

    #[test]
    fn session_ids_cannot_be_paths() {
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "C:", "C:/x", ".state", "x."] {
            assert!(!valid_session_id(bad), "{bad:?}");
            assert!(resolve_session(bad).is_none(), "{bad:?}");
        }
        assert!(valid_session_id("20261216-101500-a1b2c3"));
    }

    #[test]
    fn settings_reach_a_session_and_overrides_pick_the_route() {
        let set = |v: Value| -> Map<String, Value> { serde_json::from_value(v).unwrap() };
        let s = set(json!({
            "bash_timeout_s": 30, "service_tier": "flex", "compaction": { "enabled": true, "threshold_tokens": 9000 },
            "shell_environment_policy": { "exclude": ["SECRET_*"] }, "stream_max_retries": "many",
            "gateway": { "api_base": "https://gw/v1", "anthropic_api_base": "https://gw/anthropic", "api_key_env": "GW" }
        }));
        let cfg = config_from_settings(&s, None, false);
        assert_eq!((cfg.bash_timeout_s, cfg.service_tier.as_deref()), (30, Some("flex")));
        assert_eq!(cfg.compaction.threshold_tokens, Some(9000));
        assert_eq!(cfg.compaction.keep_recent_tokens, 20_000);
        assert!(cfg.shell_environment_policy.is_some());
        assert_eq!(unusable_settings(&s), ["stream_max_retries"]);

        let routed = config_with_overrides(s.clone(), None, false, &set(json!({ "model": "claude-opus-5-5" })));
        assert_eq!((routed.provider.as_str(), routed.api_base.as_str()), (providers::ANTHROPIC, "https://gw/anthropic"));

        let mine = set(json!({ "api_base": "http://localhost:1234/v1", "api_key_env": "LOCAL", "model": "local" }));
        let other = config_with_overrides(mine, None, false, &set(json!({ "provider": "anthropic" })));
        assert_eq!(other.api_base, "https://api.anthropic.com");
        assert_eq!(other.key_env(), Some("ANTHROPIC_API_KEY"));
        assert_eq!(other.model, "claude-opus-5-5");
    }

    #[test]
    fn trust_is_read_in_both_forms() {
        let s: Map<String, Value> = serde_json::from_value(json!({ "projects": {
            "C:\\New": "trusted", "C:\\No": "untrusted", "C:\\Old": { "trusted": true }, "C:\\Odd": 5
        } })).unwrap();
        let at = |k: &str| trust_in(&s, &[k.to_string()]);
        assert_eq!((at("c:\\new"), at("C:\\No"), at("C:\\Old"), at("C:\\Odd")), (Some(true), Some(false), Some(true), None));
    }

    #[test]
    fn user_settings_can_cap_turns_and_cost() {
        let set = |v: Value| -> Map<String, Value> { serde_json::from_value(v).unwrap() };
        let cfg = config_from_settings(&set(json!({"max_turns": 7, "max_cost_usd": 2.5})), None, false);
        assert_eq!(cfg.max_turns, Some(7));
        assert_eq!(cfg.max_cost_usd, Some(2.5));
        // Nonsense values are ignored, leaving the defaults.
        let defaults = config_from_settings(&Map::new(), None, false);
        let bad = config_from_settings(&set(json!({"max_turns": 0, "max_cost_usd": -1})), None, false);
        assert_eq!(bad.max_turns, defaults.max_turns);
        assert_eq!(bad.max_cost_usd, None);
    }
}
