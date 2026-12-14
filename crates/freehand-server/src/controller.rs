//! Session controller wrapping `Agent` + `Snapshots` + live SSE event buffering for the web UI.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::broadcast;

use freehand_core::agent::{Agent, AgentEvent};
use freehand_core::providers::StreamSignal;
use freehand_core::win;
use freehand_session::{export, hooks, session, snapshots::Snapshots};

pub const BUFFER_CAP: usize = 512;

#[derive(Clone)]
pub struct Controller {
    pub id: String,
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub agent: Arc<tokio::sync::Mutex<Agent>>,
    pub snaps: Arc<Snapshots>,
    pub busy: Arc<AtomicBool>,
    pub events_tx: broadcast::Sender<Value>,
    buf: Arc<Mutex<(u64, VecDeque<Value>)>>,
}

impl Controller {
    pub fn open(session_dir: PathBuf) -> Result<Self, String> {
        let mut ag = Agent::open(&session_dir).map_err(|e| e.to_string())?;
        ag.steerable = true;
        let cwd = PathBuf::from(&ag.cfg.workdir);
        let settings = session::load_settings();
        hooks::attach(&mut ag, &settings, &cwd);
        let snaps = Arc::new(Snapshots::new(&session_dir, &cwd));
        let (events_tx, _) = broadcast::channel(512);
        let id = session_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| ag.meta.session_id.clone());

        Ok(Self {
            id,
            dir: session_dir,
            cwd,
            agent: Arc::new(tokio::sync::Mutex::new(ag)),
            snaps,
            busy: Arc::new(AtomicBool::new(false)),
            events_tx,
            buf: Arc::new(Mutex::new((0, VecDeque::with_capacity(BUFFER_CAP)))),
        })
    }

    pub fn emit(&self, mut payload: Value) {
        let mut g = self.buf.lock().unwrap();
        g.0 += 1;
        let seq = g.0;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("seq".into(), json!(seq));
        }
        if g.1.len() >= BUFFER_CAP {
            g.1.pop_front();
        }
        g.1.push_back(payload.clone());
        let _ = self.events_tx.send(payload);
    }

    pub fn current_seq(&self) -> u64 {
        self.buf.lock().unwrap().0
    }

    pub fn replay_after(&self, after: u64) -> Vec<Value> {
        let g = self.buf.lock().unwrap();
        g.1.iter()
            .filter(|ev| ev.get("seq").and_then(Value::as_u64).is_some_and(|s| s > after))
            .cloned()
            .collect()
    }

    pub async fn state_json(&self) -> Value {
        let ag = self.agent.lock().await;
        let info = session::info(&self.dir);
        let ctx_win = ag.cfg.context_window;
        let ctx_used = ag.meta.last_context_tokens;
        json!({
            "id": self.id,
            "cwd": info.cwd,
            "title": info.title,
            "pinned": info.pinned,
            "archived": info.archived,
            "busy": self.busy.load(Ordering::SeqCst),
            "model": ag.cfg.model,
            "provider": ag.cfg.provider,
            "reasoning_effort": ag.cfg.reasoning_effort,
            "context_window": ctx_win,
            "context_used": ctx_used,
            "input_tokens": ag.meta.input_tokens,
            "cached_tokens": ag.meta.cached_tokens,
            "output_tokens": ag.meta.output_tokens,
            "cost_usd": ag.meta.cost_usd,
            "turn": ag.meta.turn,
            "model_calls": ag.meta.model_calls,
            "tool_calls": ag.meta.tool_calls,
            "queued": Vec::<Value>::new(),
        })
    }

    pub async fn send_message(&self, text: String, images: Vec<(String, Vec<u8>)>) -> Result<Value, String> {
        if self.busy.load(Ordering::SeqCst) {
            let ag = self.agent.lock().await;
            ag.queue_message(text.clone());
            self.emit(json!({ "type": "queued", "text": text }));
            return Ok(json!({ "queued": true }));
        }
        self.busy.store(true, Ordering::SeqCst);
        self.emit(json!({ "type": "user", "text": text }));

        let this = self.clone();
        tokio::spawn(async move {
            // Snapshot files before executing agent turn
            let _ = this
                .snaps
                .checkpoint(text.lines().next().unwrap_or("turn"));

            let mut ag = this.agent.lock().await;
            let mut rx = ag.observer.subscribe();
            let this_ev = this.clone();
            let fwd = tokio::spawn(async move {
                while let Ok(ev) = rx.recv().await {
                    if let Some(js) = map_agent_event(&ev) {
                        this_ev.emit(js);
                    }
                }
            });

            let img_refs: Vec<(&str, &[u8])> = images
                .iter()
                .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
                .collect();
            let outcome = ag.run_turn(&text, &img_refs).await;
            fwd.abort();
            drop(ag);

            if let Some(last) = this.snaps.entries().last() {
                let _ = this.snaps.finish(&last.commit);
            }
            this.busy.store(false, Ordering::SeqCst);
            match outcome {
                Ok(reply) => {
                    this.emit(json!({ "type": "turn_end", "status": "replied", "summary": reply, "state": this.state_json().await }));
                }
                Err(err) => {
                    this.emit(json!({ "type": "turn_end", "status": "error", "error": err, "state": this.state_json().await }));
                }
            }
        });

        Ok(json!({ "started": true }))
    }

    pub async fn interrupt(&self) {
        let ag = self.agent.lock().await;
        ag.cancel.store(true, Ordering::SeqCst);
    }

    pub fn changes_json(&self, commit: Option<&str>) -> Value {
        if let Some(msg) = &self.snaps.disabled {
            return json!({ "disabled": msg, "files": [], "diff": "" });
        }
        let entries = self.snaps.entries();
        let target = commit.map(str::to_string).or_else(|| entries.last().map(|e| e.commit.clone()));
        let Some(c) = target else {
            return json!({ "files": [], "diff": "" });
        };
        let files: Vec<Value> = self
            .snaps
            .changes_since(&c)
            .unwrap_or_default()
            .into_iter()
            .map(|(status, path)| json!({ "status": status, "path": path }))
            .collect();
        let diff = self.snaps.diff(&c, 200_000).unwrap_or_default();
        json!({ "commit": c, "files": files, "diff": diff })
    }

    pub async fn run_user_shell(&self, command: &str, share: bool) -> Result<Value, String> {
        let shell = win::resolve_shell();
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        let tmp = self.dir.join(".state").join("user_shell.txt");
        let cancel = Arc::new(AtomicBool::new(false));
        let cwd = self.cwd.clone();
        let cmd_owned = command.to_string();
        let out = tokio::task::spawn_blocking(move || {
            win::run_command_in_job(&shell, &cmd_owned, &cwd, &env, 120, 40_000, &tmp, &cancel)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

        if share {
            let note = format!(
                "I ran this command myself:\n$ {command}\n{}\n[exit {}]",
                out.truncated_output.trim_end(),
                out.exit_code
            );
            let mut ag = self.agent.lock().await;
            let prov = ag.provider;
            let item = freehand_core::providers::user_item(prov, &note, &[]);
            ag.items.push(item);
            let _ = ag.save_transcript();
        }
        Ok(json!({ "exit_code": out.exit_code, "output": out.truncated_output }))
    }

    pub fn history_json(&self) -> Vec<Value> {
        export::web_history(&self.dir)
    }
}

fn map_agent_event(ev: &AgentEvent) -> Option<Value> {
    match ev {
        AgentEvent::ModelCall { turn, model } => Some(json!({ "type": "model_call", "turn": turn, "model": model })),
        AgentEvent::Stream(StreamSignal::TextDelta(d)) => Some(json!({ "type": "delta", "kind": "text", "text": d })),
        AgentEvent::Stream(StreamSignal::ReasoningDelta(d)) => Some(json!({ "type": "delta", "kind": "reasoning", "text": d })),
        AgentEvent::Stream(StreamSignal::TransportFallback(m)) => Some(json!({ "type": "transport_fallback", "message": m })),
        AgentEvent::Retry { attempt, max, wait_s, reason } => Some(json!({
            "type": "retry", "attempt": attempt, "max_retries": max, "wait_s": wait_s, "reason": reason
        })),
        AgentEvent::ToolStart { call_id, name, args, .. } => Some(json!({
            "type": "tool_start", "call_id": call_id, "name": name, "args": args
        })),
        AgentEvent::ToolEnd { call_id, name, args, result } => Some(json!({
            "type": "tool_end", "call_id": call_id, "name": name, "args": args, "result": result
        })),
        _ => None,
    }
}
