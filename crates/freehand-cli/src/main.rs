//! Native Windows CLI binary (`freehand.exe`): interactive VT harness, headless `-p`/`--json`, Web UI, MCP, ACP, & utilities.

mod brand;
mod meter;
mod render;
mod routes;
mod style;
mod tui;
mod turns;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde_json::{json, Value};

use freehand_core::agent::{Agent, AgentEvent, VERSION};
use freehand_core::auth::{self, Store};
use freehand_core::providers::{ProviderKind, StreamSignal};
use freehand_core::win;
use freehand_mcp::{acp, mcp};
use freehand_server::{daemon, server};
use freehand_session::{export, hooks, session, stats};

#[derive(Parser)]
#[command(name = "freehand", version = VERSION, about = "Freehand native Windows agent harness")]
struct Cli {
    /// Prompt to run headlessly (use `-` to read from stdin)
    #[arg(short = 'p', long = "print")]
    task: Option<String>,
    /// Emit Schema 1 NDJSON event stream in `-p` mode
    #[arg(long)]
    json: bool,
    /// Continue the most recent session in this folder
    #[arg(short = 'c', long = "continue")]
    cont: bool,
    /// Resume a session by ID or prefix
    #[arg(long)]
    resume: Option<String>,
    /// Fork before continuing/resuming
    #[arg(long)]
    fork: bool,
    /// Working directory override
    #[arg(short = 'C', long = "dir")]
    dir: Option<PathBuf>,
    /// Model override
    #[arg(short = 'm', long)]
    model: Option<String>,
    /// Provider override (openai-responses, openai-chat, anthropic)
    #[arg(long)]
    provider: Option<String>,
    /// Reasoning effort override (none, low, medium, high, xhigh, max)
    #[arg(long)]
    effort: Option<String>,
    /// Auto-trust project instructions in this directory
    #[arg(long)]
    allow_project_instructions: bool,
    /// Disable project instructions in this directory
    #[arg(long)]
    no_project_instructions: bool,
    /// Max loop turns
    #[arg(long)]
    max_turns: Option<u64>,
    /// Optional initial prompt for interactive mode
    prompt_arg: Option<String>,

    #[command(subcommand)]
    cmd: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Sign in with ChatGPT or save an API key / cloud preset
    Login {
        service: Option<String>,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        key_env: Option<String>,
        #[arg(long)]
        api_base: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        resource: Option<String>,
        #[arg(long)]
        deployment: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        no_browser: bool,
        #[arg(long)]
        default: bool,
    },
    /// Remove ChatGPT sign-in or saved API keys
    Logout { service: Option<String> },
    /// Show configured credentials, home path, and defaults
    Status,
    /// List available models or sync remote metadata catalog
    Models {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        sync: bool,
    },
    /// List, export, or remove recorded sessions
    Sessions {
        #[arg(long)]
        all: bool,
        #[command(subcommand)]
        sub: Option<SessionsCmd>,
    },
    /// Inspect and verify API call trace for a session
    Trace {
        session_id: Option<String>,
        #[arg(long)]
        request: Option<u64>,
        #[arg(long)]
        verify: bool,
    },
    /// List discovered skills
    Skills,
    /// Manage MCP servers or call tools directly
    Mcp {
        #[command(subcommand)]
        sub: Option<McpCmd>,
    },
    /// Run Agent Client Protocol (ACP v1) stdio JSON-RPC server
    Acp,
    /// Start the Freehand Web UI & Workbench on 127.0.0.1
    Web {
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long)]
        no_browser: bool,
        #[arg(long)]
        stop: bool,
    },
    /// Show token and cost summary
    Stats {
        #[arg(long, default_value_t = 7)]
        days: u64,
        #[arg(long)]
        by_model: bool,
    },
    /// Verify native Windows shell, git, credentials, and environment health
    Doctor,
    /// Remove sessions that have been in the trash for more than `--days` days
    Gc {
        #[arg(long, default_value_t = 30)]
        days: u64,
        #[arg(long)]
        dry_run: bool,
    },
    /// Check configuration and credentials validity
    Check {
        #[arg(long)]
        live: bool,
    },
    /// Install freehand.exe into %LOCALAPPDATA%\Programs\Freehand and add to User PATH
    Install,
    /// Remove installed freehand.exe from %LOCALAPPDATA%\Programs\Freehand and User PATH
    Uninstall,
}

#[derive(Subcommand)]
enum SessionsCmd {
    /// Export a session transcript to HTML or Markdown
    Export {
        session_id: String,
        #[arg(long)]
        html: bool,
        #[arg(long)]
        md: bool,
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
    },
    /// Move a session to `~/.freehand/trash`
    Rm { session_id: String },
}

#[derive(Subcommand)]
enum McpCmd {
    List,
    Add {
        name: String,
        #[arg(long)]
        url: Option<String>,
        #[arg(long = "header")]
        headers: Vec<String>,
        #[arg(long = "env")]
        envs: Vec<String>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    Remove { name: String },
    /// List a server's tools, or show one tool with its input schema
    Tools {
        name: String,
        tool: Option<String>,
        /// Keep the server running in the background between calls
        #[arg(long)]
        persistent: bool,
    },
    Call {
        name: String,
        tool: String,
        #[arg(default_value = "{}")]
        args_json: String,
        /// Keep the server running in the background between calls
        #[arg(long)]
        persistent: bool,
    },
    /// Run a server's background process (`--persistent` starts it)
    Daemon {
        name: String,
        #[arg(long, default_value_t = mcp::IDLE_TIMEOUT_S)]
        idle_s: u64,
    },
}

#[tokio::main]
async fn main() {
    win::ensure_utf8_console();
    let cli = Cli::parse();
    let cwd = cli
        .dir
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let code = match run(cli, cwd).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("freehand: {e}");
            if win::is_standalone_console() {
                eprint!("\nPress Enter to exit...");
                let _ = io::stderr().flush();
                let mut _line = String::new();
                let _ = io::stdin().read_line(&mut _line);
            }
            1
        }
    };
    std::process::exit(code);
}

async fn run(cli: Cli, cwd: PathBuf) -> Result<i32, String> {
    if let Some(sub) = cli.cmd {
        return run_subcommand(sub, cwd).await;
    }

    if cli.allow_project_instructions {
        let _ = session::set_trust(&cwd, true);
    } else if cli.no_project_instructions {
        let _ = session::set_trust(&cwd, false);
    }

    let mut ov = serde_json::Map::new();
    if let Some(m) = &cli.model {
        ov.insert("model".into(), json!(m));
    }
    if let Some(p) = &cli.provider {
        ov.insert("provider".into(), json!(p));
    }
    if let Some(e) = &cli.effort {
        ov.insert("reasoning_effort".into(), json!(e));
    }
    if let Some(t) = cli.max_turns {
        ov.insert("max_turns".into(), json!(t));
    }

    let session_dir = if let Some(id) = &cli.resume {
        session::find_session(id)?
    } else if cli.cont {
        session::for_cwd(&cwd)
            .into_iter()
            .next()
            .map(|s| s.path)
            .ok_or_else(|| "No earlier session found in this directory".to_string())?
    } else {
        session::create(
            Some(&cwd),
            cli.task.is_none(),
            (!ov.is_empty()).then_some(&ov),
            None,
        )
        .map_err(|e| e.to_string())?
    };

    let session_dir = if cli.fork && (cli.resume.is_some() || cli.cont) {
        session::fork(&session_dir, None, None).map_err(|e| e.to_string())?
    } else {
        session_dir
    };

    if cli.task.is_some() && (cli.resume.is_some() || cli.cont) && !ov.is_empty() {
        let flags: Vec<String> = ov.keys().map(|k| k.replace('_', "-")).collect();
        eprintln!("Ignored for a resumed session: {}.", flags.join(", "));
    }

    if let Some(task) = cli.task {
        let prompt = if task == "-" {
            let mut s = String::new();
            io::stdin().read_to_string(&mut s).map_err(|e| e.to_string())?;
            s
        } else {
            task
        };
        let mut ag = Agent::open(&session_dir).map_err(|e| e.to_string())?;
        if let Some(problem) = session::credentials_problem(&ag.cfg) {
            // Before any request: the service would only answer 401.
            if cli.json {
                println!("{}", json!({ "schema": 1, "type": "result", "status": "error", "summary": problem }));
            }
            if ag.items.is_empty() {
                let _ = session::delete_forever(&session_dir);
            }
            eprintln!("freehand: {problem}");
            return Ok(2);
        }
        hooks::attach(&mut ag, &session::load_settings(), &cwd);
        let sid = session_dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if cli.json {
            println!(
                "{}",
                json!({
                    "schema": 1,
                    "type": "session_start",
                    "session_id": sid,
                    "model": ag.cfg.model,
                    "provider": ag.cfg.provider,
                    "cwd": cwd.display().to_string(),
                })
            );
        }
        let mut rx = ag.observer.subscribe();
        let json_mode = cli.json;
        let logger = tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if json_mode {
                    let row = match ev {
                        AgentEvent::ModelCall { turn, model } => {
                            json!({"schema": 1, "type": "model_call", "turn": turn, "model": model})
                        }
                        AgentEvent::Stream(StreamSignal::TextDelta(t)) => {
                            json!({"schema": 1, "type": "delta", "kind": "text", "text": t})
                        }
                        AgentEvent::Stream(StreamSignal::ReasoningDelta(t)) => {
                            json!({"schema": 1, "type": "delta", "kind": "reasoning", "text": t})
                        }
                        AgentEvent::ToolStart {
                            call_id,
                            name,
                            args,
                            ..
                        } => {
                            json!({"schema": 1, "type": "tool_start", "call_id": call_id, "name": name, "args": args})
                        }
                        AgentEvent::ToolEnd {
                            call_id,
                            name,
                            result,
                            ..
                        } => {
                            json!({"schema": 1, "type": "tool_end", "call_id": call_id, "name": name, "result": result})
                        }
                        AgentEvent::Compaction {
                            tokens_before,
                            estimated_after,
                            fallback,
                            error,
                        } => {
                            json!({"schema": 1, "type": "compaction", "tokens_before": tokens_before, "estimated_after": estimated_after, "fallback": fallback, "error": error})
                        }
                        AgentEvent::Retry { attempt, max, wait_s, reason } => {
                            json!({"schema": 1, "type": "retry", "attempt": attempt, "max": max, "wait_s": wait_s, "reason": reason})
                        }
                        AgentEvent::TurnEnd { status, summary } => {
                            json!({"schema": 1, "type": "result", "status": status, "summary": summary})
                        }
                        _ => continue,
                    };
                    println!("{row}");
                } else {
                    match ev {
                        AgentEvent::ToolStart { name, args, .. } => {
                            let desc = args
                                .get("description")
                                .or_else(|| args.get("command"))
                                .and_then(Value::as_str)
                                .unwrap_or(&name);
                            eprintln!("[bash] {desc}");
                        }
                        AgentEvent::Retry {
                            attempt,
                            max,
                            wait_s,
                            reason,
                        } => {
                            // 0 stands for no limit, as when the network is down
                            let of = if max == 0 { String::new() } else { format!("/{max}") };
                            eprintln!("[retry {attempt}{of} in {wait_s:.1}s] {reason}");
                        }
                        AgentEvent::CompactionStart { tokens_before, reason } => {
                            eprintln!("[compact] {tokens_before} tok ({reason})...");
                        }
                        _ => {}
                    }
                }
            }
        });
        let trusted = !cli.no_project_instructions
            && (cli.allow_project_instructions || session::trust(&cwd) == Some(true));
        let full = if ag.items.is_empty() {
            format!("{}{}", session::context_block(&cwd, trusted), prompt)
        } else {
            prompt
        };
        let out = ag.run_turn(&full, &[]).await;
        drop(ag);
        let _ = logger.await; // the last events of a failed turn must come out too
        let out = out?;
        if !cli.json {
            println!("{out}");
        }
        return Ok(0);
    }

    tui::run_interactive(session_dir, cwd, cli.prompt_arg)
        .await
        .map_err(|e| e.to_string())
}

fn read_secret_prompt(label: &str) -> Result<String, String> {
    eprint!("Paste {label} API key: ");
    let _ = io::stderr().flush();
    // Temporarily disable console line echo when reading interactive stdin key
    let use_raw = crossterm::terminal::enable_raw_mode().is_ok();
    let mut key = String::new();
    if use_raw {
        loop {
            if let Ok(crossterm::event::Event::Key(ke)) = crossterm::event::read() {
                if ke.kind != crossterm::event::KeyEventKind::Press
                    && ke.kind != crossterm::event::KeyEventKind::Repeat
                {
                    continue;
                }
                match ke.code {
                    crossterm::event::KeyCode::Enter => break,
                    crossterm::event::KeyCode::Esc => {
                        key.clear();
                        break;
                    }
                    crossterm::event::KeyCode::Backspace => {
                        key.pop();
                    }
                    crossterm::event::KeyCode::Char(c)
                        if !ke
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL) =>
                    {
                        key.push(c);
                    }
                    _ => {}
                }
            }
        }
        let _ = crossterm::terminal::disable_raw_mode();
        eprintln!();
    } else {
        io::stdin().read_line(&mut key).map_err(|e| e.to_string())?;
    }
    Ok(key.trim().to_string())
}

fn read_line_prompt(label: &str) -> Result<String, String> {
    eprint!("{label}: ");
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

fn mcp_server(name: &str, cwd: &std::path::Path) -> Result<mcp::ServerSpec, String> {
    let mut known = mcp::servers(cwd);
    known.remove(name).ok_or_else(|| {
        let names: Vec<String> = known.into_keys().collect();
        let have = if names.is_empty() { "none is set up (`freehand mcp add`)".into() } else { names.join(", ") };
        format!("Unknown MCP server `{name}`; available: {have}")
    })
}

async fn run_subcommand(cmd: Commands, cwd: PathBuf) -> Result<i32, String> {
    match cmd {
        Commands::Login {
            service,
            api_key,
            key_env,
            api_base,
            provider,
            region,
            resource,
            deployment,
            project,
            no_browser,
            default,
        } => {
            let store = Store::default();
            let svc = service.unwrap_or_else(|| "chatgpt".into());
            if svc == "chatgpt" && api_key.is_none() && api_base.is_none() {
                let (acct, _) = store
                    .login_chatgpt(false, |url| {
                        println!("Sign in at:\n{url}");
                        if !no_browser {
                            let _ = win::open_url(url);
                        }
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                println!(
                    "Signed in with ChatGPT ({}).",
                    acct["email"].as_str().unwrap_or("ok")
                );
                return Ok(0);
            }
            let preset = session::find_service(&svc);
            if preset.is_none() && api_base.is_none() {
                return Err(format!("Unknown service preset `{svc}` (or pass `--api-base`)"));
            }
            let target_auth = preset.map(|p| p.auth_mode).unwrap_or("api_key");
            // A key for another address is never saved under a service's own name: it would replace that service's key.
            let own_address = api_base.is_none() || preset.is_some_and(|p| Some(p.api_base) == api_base.as_deref());
            let target_env = key_env
                .or_else(|| preset.filter(|_| own_address).map(|p| p.api_key_env.to_string()))
                .filter(|s| !s.is_empty() || target_auth == "google")
                .ok_or("Name the environment variable that holds the key for this address with --key-env.")?;
            let mut target_base = api_base
                .or_else(|| preset.map(|p| p.api_base.to_string()))
                .unwrap_or_default();
            if target_base.contains("{region}") {
                let r = region.unwrap_or_else(|| "us-east-1".into());
                target_base = target_base.replace("{region}", &r);
            }
            if target_base.contains("{resource}") {
                let res = match resource {
                    Some(v) => v,
                    None => read_line_prompt("Azure resource name (e.g. my-resource)")?,
                };
                if res.trim().is_empty() {
                    return Err("Missing Azure --resource name".into());
                }
                target_base = target_base.replace("{resource}", res.trim());
            }
            if target_base.contains("{project}") {
                let proj = match project {
                    Some(v) => v,
                    None => read_line_prompt("Google Cloud project ID (e.g. my-project)")?,
                };
                if proj.trim().is_empty() {
                    return Err("Missing Google Cloud --project ID".into());
                }
                target_base = target_base.replace("{project}", proj.trim());
            }
            let target_prov = provider
                .or_else(|| preset.map(|p| p.provider.to_string()))
                .unwrap_or_else(|| freehand_core::providers::RESPONSES.to_string());
            let target_model = deployment
                .or_else(|| preset.map(|p| p.default_model.to_string()))
                .unwrap_or_else(|| session::DEFAULT_MODEL.to_string());

            let label = preset.map(|p| p.label).unwrap_or(svc.as_str());
            if target_auth == "google" {
                let _ = freehand_core::auth::google_access_token(false)
                    .await
                    .map_err(|e| e.to_string())?;
                session::save_setting("provider", json!(target_prov))?;
                session::save_setting("api_base", json!(target_base))?;
                session::save_setting("auth", json!("google"))?;
                session::save_setting("model", json!(target_model))?;
                println!("Configured {} ({}) as default provider.", label, target_base);
                return Ok(0);
            }
            let key = match api_key {
                Some(k) => k,
                None => read_secret_prompt(label)?,
            };
            if key.is_empty() {
                return Err("Empty API key".into());
            }
            store
                .set_api_key(&target_env, Some(&key))
                .map_err(|e| e.to_string())?;
            if default {
                session::save_setting("provider", json!(target_prov))?;
                session::save_setting("api_base", json!(target_base))?;
                session::save_setting("api_key_env", json!(target_env))?;
                session::save_setting("auth", json!(target_auth))?;
                session::save_setting("model", json!(target_model))?;
            }
            println!(
                "Saved key {} for {} in {}",
                target_env,
                label,
                store.path.display()
            );
            Ok(0)
        }
        Commands::Logout { service } => {
            let store = Store::default();
            if service.as_deref() == Some("chatgpt") || service.is_none() {
                let _ = store.logout_chatgpt().await;
            }
            if let Some(svc) = service.as_deref().and_then(session::find_service) {
                if !svc.api_key_env.is_empty() {
                    let _ = store.set_api_key(svc.api_key_env, None);
                }
            }
            println!("Logged out.");
            Ok(0)
        }
        Commands::Status => {
            let store = Store::default();
            let cfg = session::new_config(Some(&cwd), true);
            println!("Freehand {VERSION} (Windows native Rust)");
            println!("Home:     {}", win::home_dir().display());
            println!("Shell:    {}", win::resolve_shell().executable.display());
            println!(
                "Default:  {} ({}, {})",
                cfg.model, cfg.reasoning_effort, cfg.provider
            );
            println!(
                "ChatGPT:  {}",
                if store.has_login() { "signed in" } else { "no" }
            );
            let keys: Vec<String> = store.api_keys().into_keys().collect();
            println!(
                "Saved keys: {}",
                if keys.is_empty() {
                    "none".into()
                } else {
                    keys.join(", ")
                }
            );
            Ok(0)
        }
        Commands::Models { all, provider, sync } => {
            if sync {
                let count = session::sync_models_catalog().await?;
                println!("Synced {count} models into {}", win::home_dir().join("models.json").display());
                return Ok(0);
            }
            let mut cfg = session::new_config(Some(&cwd), true);
            if let Some(p_id) = provider.as_deref() {
                if let Some(preset) = session::find_service(p_id) {
                    cfg.api_base = preset.api_base.to_string();
                    cfg.provider = preset.provider.to_string();
                    cfg.api_key_env = (!preset.api_key_env.is_empty()).then(|| preset.api_key_env.to_string());
                    cfg.auth = preset.auth_mode.to_string();
                } else {
                    let kind = ProviderKind::from_name(p_id);
                    if kind.as_str() != p_id {
                        return Err(format!("Unknown provider `{p_id}`"));
                    }
                    if cfg.provider != p_id {
                        cfg.api_base = kind.default_api_base().into();
                        cfg.api_key_env = None;
                        cfg.auth = "auto".into();
                    }
                    cfg.provider = p_id.to_string();
                }
            }
            let store = Store::default();
            let tok = cfg.credential(&store, false).await.map_err(|e| e.to_string())?.0;
            match auth::list_models(tok.as_deref(), &cfg.api_base).await {
                Ok(list) => {
                    for (slug, name) in list {
                        if all || slug == name {
                            println!("  {slug}");
                        } else {
                            println!("  {slug:<30} {name}");
                        }
                    }
                    Ok(0)
                }
                Err(e) => Err(e.to_string()),
            }
        }
        Commands::Sessions { all, sub } => match sub {
            None => {
                let list = if all {
                    session::all_sessions()
                } else {
                    session::for_cwd(&cwd)
                };
                for s in list {
                    println!(
                        "  {}  {:<24}  {}",
                        s.id,
                        s.model,
                        if s.title.is_empty() {
                            "(untitled)"
                        } else {
                            &s.title
                        }
                    );
                }
                Ok(0)
            }
            Some(SessionsCmd::Export {
                session_id,
                html,
                md,
                output,
            }) => {
                let dir = session::find_session(&session_id)?;
                let info = session::info(&dir);
                let title = if info.title.is_empty() {
                    &info.id
                } else {
                    &info.title
                };
                let as_md = md || (!html && output.as_ref().is_some_and(|p| p.extension().and_then(|e| e.to_str()) == Some("md")));
                let body = if as_md {
                    session::export_markdown(&dir)
                } else {
                    export::export_html(&dir, title)
                };
                match output {
                    Some(path) => {
                        fs::write(&path, body).map_err(|e| e.to_string())?;
                        println!("Exported to {}", path.display());
                    }
                    None => print!("{body}"),
                }
                Ok(0)
            }
            Some(SessionsCmd::Rm { session_id }) => {
                let dir = session::find_session(&session_id)?;
                let dst = session::trash(&dir).map_err(|e| e.to_string())?;
                println!("Moved session to {}", dst.display());
                Ok(0)
            }
        },
        Commands::Trace {
            session_id,
            request,
            verify,
        } => {
            let dir = match session_id {
                Some(id) => session::find_session(&id)?,
                None => session::all_sessions()
                    .into_iter()
                    .next()
                    .map(|s| s.path)
                    .ok_or_else(|| "No sessions".to_string())?,
            };
            let reader = freehand_core::calltrace::Reader::open(&dir);
            if verify {
                for n in reader.requests.keys() {
                    reader.body(*n).map_err(|e| format!("Request #{n}: {e}"))?;
                }
                println!("Verified {} request(s) in {}.", reader.requests.len(), dir.display());
                return Ok(0);
            }
            for (n, r) in &reader.requests {
                if request.is_some_and(|want| want != *n) {
                    continue;
                }
                let body = reader.body(*n)?;
                let resp = reader.responses.get(n);
                let outcome = match resp {
                    Some(v) if v["ok"] == true => "ok".to_string(),
                    Some(v) => format!("error: {}", v["error"].as_str().unwrap_or("unknown")),
                    None => "no answer recorded".into(),
                };
                let secs = resp.and_then(|v| v["latency_s"].as_f64()).unwrap_or(0.0);
                let model = body["model"].as_str().unwrap_or("?");
                println!("#{n} turn={} model={model} items={} {secs:.2}s {outcome}", r.turn, r.items.len());
                if request.is_some() {
                    println!("{}", serde_json::to_string_pretty(&body).unwrap_or_default());
                }
            }
            Ok(0)
        }
        Commands::Skills => {
            for s in session::skills(&cwd, session::trust(&cwd) == Some(true)) {
                println!("  {:<24} {} ({})", s.name, s.description, s.path);
            }
            Ok(0)
        }
        Commands::Mcp { sub } => match sub.unwrap_or(McpCmd::List) {
            McpCmd::List => {
                for (n, s) in mcp::servers(&cwd) {
                    println!("  {n:<18} {}", s.describe());
                }
                Ok(0)
            }
            McpCmd::Add {
                name,
                url,
                headers,
                envs,
                command,
            } => {
                let mut s = session::read_settings()?;
                let map = s
                    .entry("mcp_servers")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or("mcp_servers in config.json must hold an object")?;
                if let Some(u) = url {
                    let mut obj = serde_json::Map::new();
                    obj.insert("url".into(), json!(u));
                    if !headers.is_empty() {
                        let mut hmap = serde_json::Map::new();
                        for h in headers {
                            if let Some((k, v)) = h.split_once('=') {
                                hmap.insert(k.trim().to_string(), json!(v.trim()));
                            }
                        }
                        obj.insert("headers".into(), Value::Object(hmap));
                    }
                    map.insert(name.clone(), Value::Object(obj));
                } else if !command.is_empty() {
                    let mut obj = serde_json::Map::new();
                    obj.insert("command".into(), json!(command[0]));
                    obj.insert("args".into(), json!(&command[1..]));
                    if !envs.is_empty() {
                        let mut emap = serde_json::Map::new();
                        for e in envs {
                            if let Some((k, v)) = e.split_once('=') {
                                emap.insert(k.trim().to_string(), json!(v.trim()));
                            }
                        }
                        obj.insert("env".into(), Value::Object(emap));
                    }
                    map.insert(name.clone(), Value::Object(obj));
                } else {
                    return Err("Provide `--url URL` or `-- COMMAND [ARGS...]`".into());
                }
                session::write_settings(&s)?;
                println!("Added MCP server `{name}`.");
                Ok(0)
            }
            McpCmd::Remove { name } => {
                let mut s = session::read_settings()?;
                if let Some(map) = s.get_mut("mcp_servers").and_then(Value::as_object_mut) {
                    map.remove(&name);
                }
                session::write_settings(&s)?;
                println!("Removed `{name}`.");
                Ok(0)
            }
            McpCmd::Tools { name, tool, persistent } => {
                let spec = mcp_server(&name, &cwd)?;
                if persistent {
                    mcp::start_daemon(&name, &spec, &cwd).await.map_err(|e| e.to_string())?;
                }
                let tools = mcp::list_tools(&name, &spec).await.map_err(|e| e.to_string())?;
                if let Some(want) = tool {
                    let t = tools
                        .iter()
                        .find(|t| t["name"] == want.as_str())
                        .ok_or_else(|| format!("{name} has no tool `{want}`"))?;
                    println!("{}", serde_json::to_string_pretty(t).unwrap_or_default());
                    return Ok(0);
                }
                for t in tools {
                    let text = t["description"].as_str().unwrap_or("");
                    println!("  {}: {}", t["name"].as_str().unwrap_or(""), text.lines().next().unwrap_or(""));
                }
                Ok(0)
            }
            McpCmd::Call { name, tool, args_json, persistent } => {
                let spec = mcp_server(&name, &cwd)?;
                let args: Value = serde_json::from_str(&args_json)
                    .map_err(|e| format!("the arguments are not valid JSON: {e}"))?;
                if persistent {
                    mcp::start_daemon(&name, &spec, &cwd).await.map_err(|e| e.to_string())?;
                }
                let res = mcp::call_tool(&name, &spec, &tool, args).await.map_err(|e| e.to_string())?;
                println!("{}", mcp::result_text(&res));
                Ok(i32::from(res["isError"] == true))
            }
            McpCmd::Daemon { name, idle_s } => {
                let spec = mcp_server(&name, &cwd)?;
                mcp::serve_daemon(&name, spec, idle_s)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(0)
            }
        },
        Commands::Acp => {
            acp::run_stdio().await.map_err(|e| e.to_string())?;
            Ok(0)
        }
        Commands::Web {
            port,
            no_browser,
            stop,
        } => {
            if stop {
                if let Some(st) = daemon::read_running() {
                    let _ = reqwest::Client::builder()
                        .no_proxy()
                        .build()
                        .map_err(|e| e.to_string())?
                        .post(format!("http://127.0.0.1:{}/api/shutdown", st.port))
                        .bearer_auth(&st.token)
                        .json(&json!({}))
                        .send()
                        .await;
                    daemon::clear_running();
                    println!("Stopped web server.");
                } else {
                    println!("No running background server recorded.");
                }
                return Ok(0);
            }
            let (addr, hub, handle) = server::start_server(cwd, port)
                .await
                .map_err(|e| e.to_string())?;
            let url = format!("http://127.0.0.1:{}/?token={}", addr.port(), hub.token);
            let _ = daemon::save_running(&daemon::WebState {
                pid: std::process::id(),
                url: url.clone(),
                port: addr.port(),
                token: hub.token.clone(),
            });
            println!("Freehand Web UI (Windows native): {url}");
            if !no_browser {
                let _ = win::open_url(&url);
            }
            let _ = handle.await;
            daemon::clear_running();
            Ok(0)
        }
        Commands::Stats { days, by_model } => {
            let s = stats::compute_stats(days);
            println!(
                "Last {} days: {} sessions · {} model calls · in {} (cached {}) · out {} · ${:.4}",
                s.days,
                s.sessions,
                s.model_calls,
                s.input_tokens,
                s.cached_tokens,
                s.output_tokens,
                s.cost_usd
            );
            if by_model && !s.by_model.is_empty() {
                println!(
                    "\n  {:<10} {:<28} {:>6} {:>10} {:>10} {:>9}",
                    "Harness", "Model", "Calls", "Input", "Output", "Cost"
                );
                for m in &s.by_model {
                    println!(
                        "  {:<10} {:<28} {:>6} {:>10} {:>10} ${:>8.4}",
                        m.harness, m.model, m.model_calls, m.input_tokens, m.output_tokens, m.cost_usd
                    );
                }
            }
            Ok(0)
        }
        Commands::Doctor => {
            let shell = win::resolve_shell();
            let git_ok = std::process::Command::new("git")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success());
            let mut env_notes = HashMap::new();
            for k in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "SSL_CERT_FILE"] {
                if let Ok(v) = std::env::var(k) {
                    env_notes.insert(
                        k,
                        if k.contains("PROXY") {
                            "***"
                        } else {
                            v.as_str()
                        }
                        .to_string(),
                    );
                }
            }
            println!("Version:      Freehand {VERSION} (x86_64-pc-windows-msvc)");
            println!("Home:         {}", win::home_dir().display());
            println!(
                "Shell:        {} (bash={})",
                shell.executable.display(),
                shell.is_bash
            );
            println!("Git:          {}", if git_ok { "ok" } else { "missing" });
            println!("Proxy/TLS:    {env_notes:?}");
            Ok(0)
        }
        Commands::Gc { days, dry_run } => {
            let mut n = 0;
            for dir in session::expired_trash(days) {
                if dry_run {
                    println!("would remove {}", dir.display());
                } else if let Err(e) = session::delete_forever(&dir) {
                    eprintln!("could not remove {}: {e}", dir.display());
                    continue;
                }
                n += 1;
            }
            println!("{} {n} session(s) from the trash.", if dry_run { "Would remove" } else { "Removed" });
            Ok(0)
        }
        Commands::Check { live } => {
            let bad = session::unusable_settings(&session::read_settings()?);
            if !bad.is_empty() {
                println!("config.json: these settings have a value that cannot be used: {}", bad.join(", "));
                return Ok(1);
            }
            let cfg = session::new_config(Some(&cwd), true);
            if let Some(p) = session::credentials_problem(&cfg) {
                println!("Config OK, credentials check: {p}");
                return Ok(1);
            }
            if live {
                let store = Store::default();
                let tok = cfg.credential(&store, false).await.map_err(|e| e.to_string())?.0;
                auth::list_models(tok.as_deref(), &cfg.api_base)
                    .await
                    .map_err(|e| format!("Live model check failed: {e}"))?;
            }
            println!(
                "Config and credentials OK ({} / {}).",
                cfg.provider, cfg.model
            );
            Ok(0)
        }
        Commands::Install => {
            let dst = install_self_to_path()?;
            println!("Installed Freehand to {}", dst.display());
            println!("Added {} to your User PATH. Open a new terminal and run `freehand`.", dst.parent().unwrap().display());
            Ok(0)
        }
        Commands::Uninstall => {
            uninstall_self_from_path()?;
            println!("Removed Freehand from %LOCALAPPDATA%\\Programs\\Freehand and User PATH.");
            Ok(0)
        }
    }
}

pub fn install_target_exe() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let trimmed = local.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("Programs").join("Freehand").join("freehand.exe");
        }
    }
    win::home_dir().join("bin").join("freehand.exe")
}

pub fn is_installed_on_system() -> bool {
    install_target_exe().is_file()
}

pub fn running_from_downloads() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let low = exe.to_string_lossy().to_ascii_lowercase();
    low.contains("\\downloads\\") || low.contains("/downloads/")
}

/// Copies the current executable to `%LOCALAPPDATA%\Programs\Freehand\freehand.exe`,
/// clears any Mark-of-the-Web `Zone.Identifier` stream, and registers it in User `PATH`.
pub fn install_self_to_path() -> Result<PathBuf, String> {
    let src = std::env::current_exe().map_err(|e| format!("cannot locate current executable: {e}"))?;
    let dst = install_target_exe();
    let dir = dst.parent().ok_or_else(|| "invalid install directory".to_string())?;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    let same_file = fs::canonicalize(&src).ok() == fs::canonicalize(&dst).ok();
    if !same_file {
        let tmp = dir.join("freehand.exe.tmp");
        fs::copy(&src, &tmp).map_err(|e| format!("copy failed: {e}"))?;
        let _ = fs::remove_file(format!("{}:Zone.Identifier", tmp.display()));
        if dst.exists() {
            let _ = fs::remove_file(&dst);
        }
        fs::rename(&tmp, &dst).map_err(|e| format!("install replace failed: {e}"))?;
    }
    let _ = fs::remove_file(format!("{}:Zone.Identifier", dst.display()));

    let dir_str = dir.to_string_lossy().replace('\'', "''");
    let ps_cmd = format!(
        "$d = '{dir_str}'; $cur = [Environment]::GetEnvironmentVariable('Path', 'User'); \
         $parts = @(); if ($cur) {{ $parts = $cur -split ';' | Where-Object {{ $_ -ne '' }} }}; \
         if (-not ($parts | Where-Object {{ $_.TrimEnd('\\') -ieq $d.TrimEnd('\\') }})) {{ \
           $next = (@($parts + $d)) -join ';'; \
           [Environment]::SetEnvironmentVariable('Path', $next, 'User') \
         }}"
    );
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .creation_flags(0x0800_0000)
        .output();
    if let Ok(res) = out {
        if !res.status.success() {
            return Err(String::from_utf8_lossy(&res.stderr).trim().to_string());
        }
    }
    Ok(dst)
}

pub fn uninstall_self_from_path() -> Result<(), String> {
    let dst = install_target_exe();
    if dst.is_file() {
        fs::remove_file(&dst).map_err(|e| format!("failed to remove {}: {e}", dst.display()))?;
    }
    if let Some(dir) = dst.parent() {
        let dir_str = dir.to_string_lossy().replace('\'', "''");
        let ps_cmd = format!(
            "$d = '{dir_str}'; $cur = [Environment]::GetEnvironmentVariable('Path', 'User'); \
             if ($cur) {{ $next = (($cur -split ';') | Where-Object {{ $_ -ne '' -and $_.TrimEnd('\\') -ine $d.TrimEnd('\\') }}) -join ';'; \
             [Environment]::SetEnvironmentVariable('Path', $next, 'User') }}"
        );
        let _ = std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
            .creation_flags(0x0800_0000)
            .output();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_parser_builds_cleanly() {
        Cli::command().debug_assert();
    }
}
