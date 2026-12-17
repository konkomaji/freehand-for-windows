//! Full-screen Windows VT interactive harness (`crossterm`) matching upstream `ui.py` & `tui.py`:
//! alternate screen + 5,000-line exit scrollback dump, atomic paste/image tokens, `/` & `@` popups,
//! `!`/`!!` live shell runs, `Ctrl+F` search, `Ctrl+R` project history, `Ctrl+G` `$EDITOR`/`notepad.exe`,
//! `Ctrl+O` expand/fold, `Esc` interrupt / `Esc Esc` rewind, `/vim`, `/mouse`, and arrow-key modals.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::terminal::{self, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute, queue};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use freehand_core::agent::{Agent, AgentConfig, AgentEvent, QueuedInbox, SessionMeta};
use freehand_core::auth::Store;
use freehand_core::providers::{self, StreamSignal};
use freehand_core::win;
use freehand_mcp::mcp;
use freehand_session::snapshots::{SnapshotError, Snapshots};
use freehand_session::{catalog, export, hooks, session, usercommands};
use freehand_winpty::{attachments, clipboard, inputs};

use crate::meter::{self, SlamStage};
use crate::render::{self, CommandEntry, LogBlock};
use crate::routes::{self, Choice, Route};
use crate::style::{self, Palette};
use crate::turns;

const MAX_EXIT_SCROLLBACK_LINES: usize = 5000;

const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show commands and keyboard shortcuts"),
    ("/diff", "show file changes since last message (/diff all: whole session, /diff PATH: one file or folder)"),
    ("/undo", "restore files changed in the last turn"),
    ("/rewind", "rewind conversation & files to an earlier turn"),
    ("/copy", "copy reply (/copy N or /copy code) to clipboard"),
    ("/fork", "fork this conversation into a new session"),
    ("/context", "open transcript.json in $EDITOR or notepad"),
    ("/thinking", "set reasoning display: titles | full | off"),
    ("/theme", "set terminal theme: auto | dark | light"),
    ("/vim", "toggle Vi navigation & editing keys in composer"),
    ("/mouse", "toggle mouse wheel scroll & drag-copy selection"),
    ("/export", "export session to .html or .md"),
    ("/new", "start a fresh session"),
    ("/resume", "resume an earlier session"),
    ("/rename", "set session title"),
    ("/status", "show model, credentials, context, and token usage"),
    ("/model", "switch model"),
    ("/effort", "set reasoning effort"),
    ("/usage", "show session tokens and cost"),
    ("/login", "configure API key or ChatGPT login"),
    ("/logout", "remove saved credentials"),
    ("/install", "install freehand onto Windows PATH"),
    ("/mcp", "list configured MCP servers"),
    ("/skills", "list available skills"),
    ("/quit", "exit Freehand"),
];

/// Commands that change the session the model is working in: they wait for the end of the turn.
const WAITS_FOR_TURN: &[&str] = &[
    "/undo", "/rewind", "/new", "/clear", "/resume", "/fork", "/branch", "/model", "/effort", "/login", "/logout",
    "/context",
];

/// How long a message in the footer stays, and how long "press again" counts.
const FLASH: Duration = Duration::from_secs(3);

struct ScreenGuard {
    mouse: bool,
    /// Another program has drawn on the screen, so the next frame is painted whole.
    repaint: bool,
    final_scrollback: Vec<String>,
}

impl ScreenGuard {
    fn enter(mouse: bool) -> io::Result<Self> {
        win::ensure_utf8_console();
        terminal::enable_raw_mode()?;
        win::set_conhost_quick_edit(!mouse);
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, EnableBracketedPaste, cursor::Hide)?;
        if mouse {
            let _ = execute!(out, EnableMouseCapture);
        }
        Ok(Self {
            mouse,
            repaint: false,
            final_scrollback: Vec::new(),
        })
    }

    /// Lends the terminal to `run` (an editor) and takes it back.
    fn suspend<T>(&mut self, run: impl FnOnce() -> T) -> T {
        let mut out = io::stdout();
        let _ = execute!(out, DisableBracketedPaste);
        let _ = execute!(out, DisableMouseCapture);
        let _ = execute!(out, LeaveAlternateScreen, cursor::Show);
        let _ = terminal::disable_raw_mode();
        let got = run();
        let _ = terminal::enable_raw_mode();
        let _ = execute!(out, EnterAlternateScreen, EnableBracketedPaste);
        win::set_conhost_quick_edit(!self.mouse);
        if self.mouse {
            let _ = execute!(out, EnableMouseCapture);
        }
        self.repaint = true;
        got
    }

    fn set_mouse(&mut self, on: bool) {
        if self.mouse == on {
            return;
        }
        self.mouse = on;
        win::set_conhost_quick_edit(!on);
        let mut out = io::stdout();
        if on {
            let _ = execute!(out, EnableMouseCapture);
        } else {
            let _ = execute!(out, DisableMouseCapture);
        }
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = execute!(out, DisableBracketedPaste, DisableMouseCapture);
        let _ = execute!(out, LeaveAlternateScreen, cursor::Show);
        let _ = terminal::disable_raw_mode();
        // Dump up to 5,000 conversation lines into native terminal scrollback on exit
        let start = self.final_scrollback.len().saturating_sub(MAX_EXIT_SCROLLBACK_LINES);
        for line in &self.final_scrollback[start..] {
            let _ = writeln!(out, "{line}");
        }
        let _ = out.flush();
    }
}

#[derive(Clone)]
struct SharedAgentState {
    dir: PathBuf,
    /// The session's folder: where its commands run and its snapshots are taken.
    cwd: PathBuf,
    cfg: AgentConfig,
    meta: SessionMeta,
    session_id: String,
}

type Images = Vec<(String, Vec<u8>)>;

enum WorkerCmd {
    RunTurn { text: String, images: Images },
    SwitchModel { route: Route, effort: String, context_window: Option<u64> },
    SetEffort(String),
    PlanUndo { force: bool },
    Undo { force: bool },
    RewindTo { turn_index: usize, force: bool },
    ShareShellNote(String),
    SetTrust(bool),
    ForkSession,
    NewSession,
    OpenSession(PathBuf),
    SaveTitle(String),
    SyncEdits,
}

type UndoInfo = (String, Vec<(String, String)>);

struct Rewound {
    /// The labels of the messages that are gone, oldest first.
    removed: Vec<String>,
    /// The message gone back to, as it was written.
    text: String,
    files: usize,
}

enum WorkerEv {
    Agent(AgentEvent),
    TurnDone { reply: Result<String, String>, state: Box<SharedAgentState> },
    StateSync(Box<SharedAgentState>),
    UndoPlan { res: Result<Option<UndoInfo>, SnapshotError>, force: bool },
    UndoResult { res: Result<Option<UndoInfo>, SnapshotError> },
    RewindResult { turn_index: usize, res: Result<Rewound, SnapshotError>, state: Box<SharedAgentState> },
    /// Another session is open. A fork goes on with the conversation that is on the screen.
    Opened { res: Result<Box<SharedAgentState>, String>, forked: bool },
    Note { text: String, warn: bool },
}

fn snap_state(ag: &Agent, cwd: &Path) -> Box<SharedAgentState> {
    let sid = ag
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| ag.meta.session_id.clone());
    Box::new(SharedAgentState {
        dir: ag.dir.clone(),
        cwd: cwd.to_path_buf(),
        cfg: ag.cfg.clone(),
        meta: ag.meta.clone(),
        session_id: sid,
    })
}

/// The folder a session works in: its own, or `fallback` when that is gone.
fn session_cwd(ag: &Agent, fallback: &Path) -> PathBuf {
    let own = PathBuf::from(&ag.cfg.workdir);
    if own.is_dir() {
        own
    } else {
        fallback.to_path_buf()
    }
}

/// What the interface keeps while sessions come and go.
#[derive(Clone, Default)]
struct Wiring {
    cancel: Arc<AtomicBool>,
    inbox: QueuedInbox,
    steer_tx: Arc<Mutex<Vec<String>>>,
}

/// The worker's hold on the session that is open.
struct Link {
    cwd: PathBuf,
    snaps: Snapshots,
    flush: mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
}

impl Link {
    /// Connects an agent to the interface. Every session goes through here: the first, and those of /new, /fork and
    /// /resume.
    fn adopt(ag: &mut Agent, cwd: PathBuf, wiring: &Wiring, ev_tx: &mpsc::UnboundedSender<WorkerEv>) -> Self {
        ag.cancel = wiring.cancel.clone();
        ag.inbox = wiring.inbox.clone();
        ag.steer_tx = wiring.steer_tx.clone();
        ag.steerable = true;
        hooks::attach(ag, &session::load_settings(), &cwd);

        let mut events = ag.observer.subscribe();
        let ev_tx = ev_tx.clone();
        let (flush, mut flushed) = mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<()>>();
        // Ends when the agent, which holds the sender, is dropped.
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    ev = events.recv() => match ev {
                        Ok(ev) => {
                            let _ = ev_tx.send(WorkerEv::Agent(ev));
                        }
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => break,
                    },
                    Some(done) = flushed.recv() => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self { snaps: Snapshots::new(&ag.dir, &cwd), cwd, flush }
    }

    /// Waits until everything the agent has reported so far is on its way to the interface.
    async fn flush(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.flush.send(tx).is_ok() {
            let _ = rx.await;
        }
    }
}

fn file_list(files: &[(String, String)]) -> String {
    let mut out = files.iter().take(20).map(|(_, p)| p.as_str()).collect::<Vec<_>>().join(", ");
    if files.len() > 20 {
        out.push_str(&format!(" and {} more", files.len() - 20));
    }
    out
}

fn files_text(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// Puts the files and the conversation back to before the message of snapshot `turn_index`.
fn rewind(ag: &mut Agent, snaps: &Snapshots, turn_index: usize, force: bool) -> Result<Rewound, SnapshotError> {
    ag.sync_transcript_edits("between turns");
    let entries = snaps.entries();
    let Some(target) = entries.get(turn_index) else {
        return Err(SnapshotError::Failed("that message has no snapshot any more".into()));
    };
    let later = entries[turn_index + 1..].iter().filter(|e| e.label == target.label).count();
    let at = turns::recorded_at(&ag.dir, &target.commit);
    let Some(cut) = turns::cut_point(&ag.items, at, &target.label, later) else {
        return Err(SnapshotError::Failed(
            "that message is no longer in the transcript (it was compacted or edited out)".into(),
        ));
    };
    let restored = snaps.restore_to(&target.commit, target.end.as_deref(), force)?;
    let _ = win::atomic_write_json(
        &snaps.index_path,
        &serde_json::to_value(&entries[..turn_index]).unwrap_or(json!([])),
    );
    turns::forget_from(&ag.dir, &target.commit);
    let text = ag.items[cut..].iter().find_map(turns::message_text).unwrap_or_default();
    ag.items.truncate(cut);
    let _ = ag.save_transcript();
    let _ = ag.save_meta();
    ag.journal("rewind", json!({ "user_index": turn_index }));
    Ok(Rewound {
        removed: entries[turn_index..].iter().map(|e| e.label.clone()).collect(),
        text,
        files: restored.len(),
    })
}

fn spawn_agent_worker(
    mut ag: Agent,
    cwd: PathBuf,
    wiring: Wiring,
) -> (mpsc::UnboundedSender<WorkerCmd>, mpsc::UnboundedReceiver<WorkerEv>) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<WorkerEv>();
    let mut link = Link::adopt(&mut ag, cwd, &wiring, &ev_tx);

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                WorkerCmd::RunTurn { text, images } => {
                    let trusted = ag.cfg.project_instructions == Some(true);
                    let full_text = if turns::needs_context(&ag.items) {
                        format!("{}{}", session::context_block(&link.cwd, trusted), text)
                    } else {
                        text.clone()
                    };
                    let start_commit = link.snaps.checkpoint(&turns::label(&text)).ok().flatten();
                    turns::record(&ag.dir, ag.items.len(), start_commit.as_deref(), &text);
                    let img_refs: Vec<(&str, &[u8])> = images
                        .iter()
                        .map(|(n, b)| (n.as_str(), b.as_slice()))
                        .collect();
                    let reply = ag.run_turn(&full_text, &img_refs).await;
                    if let Some(c) = start_commit {
                        let _ = link.snaps.finish(&c);
                    }
                    if let Ok(ref rep) = reply {
                        if ag.meta.turn <= 1 {
                            let d = ag.dir.clone();
                            let c = ag.cfg.clone();
                            let ut = text.clone();
                            let at = rep.clone();
                            tokio::spawn(async move {
                                let _ = session::auto_title(&d, &c, &ut, &at).await;
                            });
                        }
                    }
                    link.flush().await;
                    let _ = ev_tx.send(WorkerEv::TurnDone { reply, state: snap_state(&ag, &link.cwd) });
                }
                WorkerCmd::SwitchModel { route, effort, context_window } => {
                    let _ = ag.switch_api(
                        &route.model,
                        &route.provider,
                        &route.api_base,
                        route.api_key_env,
                        &route.auth,
                        ag.cfg.accounts.clone(),
                    );
                    ag.cfg.reasoning_effort = effort;
                    ag.cfg.context_window = context_window;
                    let _ = ag.save_config();
                    let _ = ev_tx.send(WorkerEv::StateSync(snap_state(&ag, &link.cwd)));
                }
                WorkerCmd::SetEffort(eff) => {
                    ag.cfg.reasoning_effort = eff;
                    let _ = ag.save_config();
                    let _ = ev_tx.send(WorkerEv::StateSync(snap_state(&ag, &link.cwd)));
                }
                WorkerCmd::PlanUndo { force } => {
                    if let Some(off) = &link.snaps.disabled {
                        let _ = ev_tx.send(WorkerEv::Note { text: off.clone(), warn: true });
                        continue;
                    }
                    let res = match link.snaps.entries().pop() {
                        Some(last) => link.snaps.changes_since(&last.commit).map(|files| Some((last.label, files))),
                        None => Ok(None),
                    };
                    if matches!(&res, Ok(Some((_, files))) if files.is_empty()) {
                        let _ = link.snaps.undo(false); // nothing to restore: the next /undo goes further back
                    }
                    let _ = ev_tx.send(WorkerEv::UndoPlan { res, force });
                }
                WorkerCmd::Undo { force } => {
                    let res = link.snaps.undo(force).map(|opt| opt.map(|(e, f)| (e.label, f)));
                    if let Ok(Some((label, files))) = &res {
                        ag.notes.push(format!(
                            "[harness] the user undid the file changes made since their message “{label}”; these files \
                             are back to their earlier state: {}.",
                            file_list(files)
                        ));
                    }
                    let _ = ev_tx.send(WorkerEv::UndoResult { res });
                }
                WorkerCmd::RewindTo { turn_index, force } => {
                    let res = rewind(&mut ag, &link.snaps, turn_index, force);
                    let state = snap_state(&ag, &link.cwd);
                    let _ = ev_tx.send(WorkerEv::RewindResult { turn_index, res, state });
                }
                WorkerCmd::ShareShellNote(note) => {
                    if let Err(e) = ag.add_user_context(&note) {
                        let _ = ev_tx.send(WorkerEv::Note {
                            text: format!("The command's output was not shared with the model: {e}"),
                            warn: true,
                        });
                    }
                    let _ = ev_tx.send(WorkerEv::StateSync(snap_state(&ag, &link.cwd)));
                }
                WorkerCmd::SetTrust(trusted) => {
                    let _ = session::set_trust(&link.cwd, trusted);
                    ag.cfg.project_instructions = Some(trusted);
                    let _ = ag.save_config();
                    let _ = ev_tx.send(WorkerEv::StateSync(snap_state(&ag, &link.cwd)));
                    let _ = ev_tx.send(WorkerEv::Note {
                        text: if trusted {
                            format!("Trusted project folder: {}", link.cwd.display())
                        } else {
                            format!("Project instructions disabled for {}", link.cwd.display())
                        },
                        warn: !trusted,
                    });
                }
                cmd @ (WorkerCmd::ForkSession | WorkerCmd::NewSession | WorkerCmd::OpenSession(_)) => {
                    let forked = matches!(cmd, WorkerCmd::ForkSession);
                    if forked && ag.items.is_empty() {
                        let _ = ev_tx.send(WorkerEv::Note {
                            text: "Nothing to fork yet: send a message first.".into(),
                            warn: false,
                        });
                        continue;
                    }
                    let dir = match cmd {
                        WorkerCmd::OpenSession(dir) => Ok(dir),
                        WorkerCmd::NewSession => session::create(Some(&link.cwd), true, None, None),
                        _ => session::fork(&ag.dir, Some(&ag.items), None),
                    };
                    let res = dir.and_then(|dir| Agent::open(&dir)).map_err(|e| e.to_string()).map(|opened| {
                        ag = opened;
                        let cwd = session_cwd(&ag, &link.cwd);
                        link = Link::adopt(&mut ag, cwd, &wiring, &ev_tx);
                        snap_state(&ag, &link.cwd)
                    });
                    let _ = ev_tx.send(WorkerEv::Opened { res, forked });
                }
                WorkerCmd::SaveTitle(title) => {
                    let _ = session::set_title(&ag.dir, &title);
                    let _ = ev_tx.send(WorkerEv::Note {
                        text: format!("Session renamed to: {title}"),
                        warn: false,
                    });
                }
                WorkerCmd::SyncEdits => {
                    ag.sync_transcript_edits("manual edit");
                    let _ = ag.save_meta();
                    let _ = ev_tx.send(WorkerEv::StateSync(snap_state(&ag, &link.cwd)));
                }
            }
        }
    });

    (cmd_tx, ev_rx)
}

/// A `!command` that is running. Its output is kept here as well as in its block, so sharing does not depend on what
/// else is on the screen.
struct ShellJob {
    id: u64,
    command: String,
    shared: bool,
    lines: Vec<String>,
    line_rx: mpsc::UnboundedReceiver<String>,
    exit_rx: tokio::sync::oneshot::Receiver<i32>,
    cancel: Arc<AtomicBool>,
}

impl ShellJob {
    fn start(id: u64, command: String, shared: bool, cwd: &Path) -> Self {
        let (line_tx, line_rx) = mpsc::unbounded_channel();
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (run, dir, stop) = (command.clone(), cwd.to_path_buf(), cancel.clone());
        tokio::task::spawn_blocking(move || {
            let _ = exit_tx.send(inputs::run_shell_streamed(&run, &dir, line_tx, stop));
        });
        Self { id, command, shared, lines: Vec::new(), line_rx, exit_rx, cancel }
    }

    /// Takes in what the command wrote since the last call and shows it in its block. Returns the exit code once it
    /// has ended, and the index of the block that changed.
    fn poll(&mut self, blocks: &mut [LogBlock]) -> (Option<i32>, Option<usize>) {
        use tokio::sync::oneshot::error::TryRecvError;
        // Asked first: once the command has ended, all of its lines are in the channel.
        let exit = match self.exit_rx.try_recv() {
            Ok(code) => Some(code),
            Err(TryRecvError::Closed) => Some(1),
            Err(TryRecvError::Empty) => None,
        };
        let seen = self.lines.len();
        while let Ok(line) = self.line_rx.try_recv() {
            self.lines.push(line);
        }
        if exit.is_none() && self.lines.len() == seen {
            return (None, None);
        }
        self.shared &= !self.cancel.load(Ordering::SeqCst);
        let at = blocks.iter().rposition(|b| matches!(b, LogBlock::ShellRun { id, .. } if *id == self.id));
        if let Some(LogBlock::ShellRun { lines, exit_code, shared, .. }) = at.map(|i| &mut blocks[i]) {
            lines.extend_from_slice(&self.lines[seen..]);
            *exit_code = exit;
            *shared = self.shared;
        }
        (exit, at)
    }
}

/// The conversation as lines, kept between frames. A block is drawn once, until it or one before it changes.
#[derive(Default)]
struct LogCache {
    key: (usize, bool, String, bool),
    lines: Vec<String>,
    snippets: Vec<String>,
    /// Where each block's lines and code snippets begin.
    starts: Vec<(usize, usize)>,
}

impl LogCache {
    fn invalidate(&mut self, from: usize) {
        if let Some(&(lines, snippets)) = self.starts.get(from) {
            self.lines.truncate(lines);
            self.snippets.truncate(snippets);
            self.starts.truncate(from);
        }
    }

    fn update(&mut self, blocks: &[LogBlock], pal: &Palette) {
        self.invalidate(blocks.len());
        for block in &blocks[self.starts.len()..] {
            self.starts.push((self.lines.len(), self.snippets.len()));
            let (cols, expanded, thinking, _) = &self.key;
            self.lines.extend(render::render_block(block, *cols, *expanded, thinking, pal, &mut self.snippets));
        }
    }
}

/// A message waiting for the model: the text it will get, and what the person typed.
struct Queued {
    sent: String,
    typed: String,
}

/// Takes everything the model has not read out of the queue, so that nothing is sent later without being seen.
fn take_inbox(wiring: &Wiring) -> Vec<(String, Images)> {
    wiring.steer_tx.lock().unwrap().clear();
    wiring.inbox.lock().unwrap().drain(..).collect()
}

/// Takes the last queued message back, if the model has not read it.
fn take_back(wiring: &Wiring, queued: &mut Vec<Queued>) -> Option<(String, Images)> {
    let sent = &queued.last()?.sent;
    // A message that has left `steer_tx` is already on the wire, though the inbox holds it until the reply ends.
    let mut steer = wiring.steer_tx.lock().unwrap();
    let mut inbox = wiring.inbox.lock().unwrap();
    let at = inbox.iter().rposition(|(text, _)| text == sent)?;
    if inbox[at].1.is_empty() && !sent.trim().is_empty() {
        let waiting = steer.iter().rposition(|t| t == sent)?;
        steer.remove(waiting);
    }
    let (_, images) = inbox.remove(at)?;
    queued.pop().map(|q| (q.typed, images))
}

/// Where the screen's conversation is cut after a rewind: each removed message is looked for from the end.
fn screen_cut(blocks: &[LogBlock], removed: &[String]) -> usize {
    removed.iter().rev().fold(blocks.len(), |keep, name| {
        let same = |b: &LogBlock| matches!(b, LogBlock::User { text, .. } if turns::label(text) == *name);
        blocks[..keep].iter().rposition(same).unwrap_or(keep)
    })
}

/// The lines that hold `query`, newest first.
fn find_lines(lines: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let query = query.to_lowercase();
    let holds = |line: &String| style::clean_text(line).to_lowercase().contains(&query);
    lines.iter().enumerate().rev().filter(|(_, line)| holds(line)).map(|(i, _)| i).collect()
}

/// Moves finished steps from the live area into the conversation.
fn settle_steps(blocks: &mut Vec<LogBlock>, group: &mut Option<Vec<CommandEntry>>, thinking: &mut String) {
    if let Some(items) = group.take() {
        blocks.push(LogBlock::CommandGroup { items });
    }
    if !thinking.is_empty() {
        let title = thinking.lines().find(|l| !l.trim().is_empty()).unwrap_or("Thinking").to_string();
        blocks.push(LogBlock::Thinking { title, body: std::mem::take(thinking) });
    }
}

fn banner(state: &SharedAgentState) -> LogBlock {
    LogBlock::Banner {
        model: state.cfg.model.clone(),
        effort: state.cfg.reasoning_effort.clone(),
        provider: providers::format_name(&state.cfg.provider).to_string(),
        cwd: state.cwd.to_string_lossy().into_owned(),
        session_id: state.session_id.clone(),
    }
}

#[derive(Clone)]
struct SelectOption {
    label: String,
    hint: String,
    value: String,
}

#[derive(Clone)]
enum ModalKind {
    InstallToPath,
    Trust,
    Model { onboarding: bool },
    Effort,
    Thinking,
    Theme,
    Resume { show_all: bool },
    LoginService { onboarding: bool },
    LogoutService,
    Rewind,
    ConfirmUndo { force: bool },
    ConflictUndo,
    ConflictRewind { turn_index: usize },
    ConfirmTrash { id: String, show_all: bool },
}

type OAuthDone = (bool, Result<(Value, bool), freehand_core::auth::AuthError>);
type OAuthRx = tokio::sync::oneshot::Receiver<OAuthDone>;

enum ActiveModal {
    Select {
        title: String,
        subtitle: String,
        options: Vec<SelectOption>,
        cursor: usize,
        kind: ModalKind,
    },
    SecretInput {
        title: String,
        env_name: String,
        preset_id: String,
        api_base_override: Option<String>,
        buf: String,
        onboarding: bool,
    },
    PlaceInput {
        title: String,
        hint: String,
        preset_id: String,
        placeholder: String,
        buf: String,
        onboarding: bool,
    },
    ReverseHistory {
        query: String,
        matches: Vec<String>,
        cursor: usize,
    },
    OAuthWaiting {
        url: String,
        onboarding: bool,
    },
}

struct Composer {
    text: String,
    cursor: usize, // byte offset aligned to UTF-8 char boundary
    pastes: Vec<(String, String)>, // (token e.g. "[Pasted text #1 +5 lines]", full_content)
    images: Vec<(String, String, Vec<u8>)>, // (token e.g. "[Image #1]", filename, bytes)
    paste_seq: usize,
    image_seq: usize,
    vim_enabled: bool,
    vim_normal: bool,
    history_idx: Option<usize>,
    draft_saved: String,
    /// The text Esc closed the completion menu at: it stays closed until the text changes.
    menu_closed_at: Option<String>,
}

impl Composer {
    fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            pastes: Vec::new(),
            images: Vec::new(),
            paste_seq: 0,
            image_seq: 0,
            vim_enabled: false,
            vim_normal: false,
            history_idx: None,
            draft_saved: String::new(),
            menu_closed_at: None,
        }
    }

    fn set_text(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
    }

    fn clear(&mut self) {
        self.set_text(String::new());
        self.pastes.clear();
        self.images.clear();
        self.history_idx = None;
    }

    /// Puts a message that was not sent back, before whatever is being written.
    fn put_back(&mut self, text: &str, images: Images) {
        let parts: Vec<&str> = [text, &self.text].into_iter().filter(|t| !t.trim().is_empty()).collect();
        self.set_text(parts.join("\n\n"));
        for (name, data) in images {
            self.attach_image(name, data);
        }
    }

    fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn insert_paste(&mut self, raw: &str) {
        let lines = raw.lines().count().max(1);
        if lines < 4 && raw.len() < 300 {
            let norm = raw.replace("\r\n", "\n");
            self.insert_str(&norm);
            return;
        }
        self.paste_seq += 1;
        let tok = format!("[Pasted text #{} +{lines} lines]", self.paste_seq);
        self.pastes.push((tok.clone(), raw.to_string()));
        self.insert_str(&tok);
    }

    fn attach_image(&mut self, name: String, bytes: Vec<u8>) -> String {
        self.image_seq += 1;
        let tok = format!("[Image #{}]", self.image_seq);
        self.images.push((tok.clone(), name, bytes));
        self.insert_str(&format!("{tok} "));
        tok
    }

    /// Deletes character before cursor, or an entire `[Pasted text #N ...]` / `[Image #N]` token atomically.
    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.text[..self.cursor];
        let token = self.tokens().find(|t| before.ends_with(*t)).map(str::len);
        if let Some(len) = token {
            let start = self.cursor - len;
            self.text.replace_range(start..self.cursor, "");
            self.cursor = start;
            return;
        }
        if let Some((idx, _)) = before.char_indices().next_back() {
            self.text.replace_range(idx..self.cursor, "");
            self.cursor = idx;
        }
    }

    fn tokens(&self) -> impl Iterator<Item = &str> {
        self.pastes.iter().map(|(t, _)| t.as_str()).chain(self.images.iter().map(|(t, _, _)| t.as_str()))
    }

    /// Deletes what follows the cursor: a character, or a whole token.
    fn delete_forward(&mut self) {
        let after = &self.text[self.cursor..];
        let token = self.tokens().find(|t| after.starts_with(*t)).map(str::len);
        let len = token.or_else(|| after.chars().next().map(char::len_utf8)).unwrap_or(0);
        self.text.replace_range(self.cursor..self.cursor + len, "");
    }

    fn move_left(&mut self) {
        if self.cursor > 0 {
            if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
                self.cursor = idx;
            }
        }
    }

    fn move_right(&mut self) {
        if self.cursor < self.text.len() {
            if let Some(ch) = self.text[self.cursor..].chars().next() {
                self.cursor += ch.len_utf8();
            }
        }
    }

    /// Moves cursor up one line in a multiline buffer; returns `false` if already on line 0.
    fn move_line_up(&mut self) -> bool {
        let before = &self.text[..self.cursor];
        let Some(cur_nl) = before.rfind('\n') else {
            return false;
        };
        let col_chars = before[cur_nl + 1..].chars().count();
        let prev_start = before[..cur_nl].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let prev_line = &self.text[prev_start..cur_nl];
        let off = prev_line
            .char_indices()
            .nth(col_chars)
            .map(|(i, _)| i)
            .unwrap_or(prev_line.len());
        self.cursor = prev_start + off;
        true
    }

    /// Moves cursor down one line in a multiline buffer; returns `false` if already on last line.
    fn move_line_down(&mut self) -> bool {
        let before = &self.text[..self.cursor];
        let cur_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col_chars = before[cur_start..].chars().count();
        let Some(next_nl_rel) = self.text[self.cursor..].find('\n') else {
            return false;
        };
        let next_start = self.cursor + next_nl_rel + 1;
        let next_end = self.text[next_start..]
            .find('\n')
            .map(|r| next_start + r)
            .unwrap_or(self.text.len());
        let next_line = &self.text[next_start..next_end];
        let off = next_line
            .char_indices()
            .nth(col_chars)
            .map(|(i, _)| i)
            .unwrap_or(next_line.len());
        self.cursor = next_start + off;
        true
    }

    fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end();
        let cut = trimmed
            .rfind(|c: char| c.is_whitespace() || c == '/' || c == '\\')
            .map(|i| i + 1)
            .unwrap_or(0);
        self.text.replace_range(cut..self.cursor, "");
        self.cursor = cut;
    }

    fn clear_and_take(&mut self) -> (String, Vec<(String, Vec<u8>)>) {
        let mut expanded = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.history_idx = None;
        for (tok, body) in self.pastes.drain(..) {
            expanded = expanded.replace(&tok, &body);
        }
        let mut imgs = Vec::new();
        for (tok, name, bytes) in self.images.drain(..) {
            if expanded.contains(&tok) {
                expanded = expanded.replace(&tok, "");
                imgs.push((name, bytes));
            }
        }
        (expanded, imgs)
    }

    fn active_at_query(&self) -> Option<(usize, String)> {
        let before = &self.text[..self.cursor];
        let last_at = before.rfind('@')?;
        if last_at > 0 && !before[..last_at].chars().next_back().unwrap_or(' ').is_whitespace() {
            return None;
        }
        let query = &before[last_at + 1..];
        if query.contains(char::is_whitespace) {
            return None;
        }
        Some((last_at, query.to_string()))
    }
}

pub async fn run_interactive(session_dir: PathBuf, cwd: PathBuf, first: Option<String>) -> io::Result<i32> {
    let settings = session::load_settings();
    let mut theme_mode = settings
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();
    let mut pal = style::palette_for(&theme_mode);
    let mut thinking_mode = settings
        .get("thinking_display")
        .and_then(Value::as_str)
        .unwrap_or("titles")
        .to_string();
    let bar_style = settings
        .get("context_bar")
        .and_then(Value::as_str)
        .unwrap_or("block")
        .to_string();

    let ag = Agent::open(&session_dir).map_err(io::Error::other)?;
    let mut cwd = session_cwd(&ag, &cwd);
    let mut state = *snap_state(&ag, &cwd);
    let wiring = Wiring::default();
    let cancel = wiring.cancel.clone();
    let (cmd_tx, mut ev_rx) = spawn_agent_worker(ag, cwd.clone(), wiring.clone());

    let mut blocks: Vec<LogBlock> = vec![banner(&state)];
    // Replay previous turns if resuming an existing session
    let past_timeline = export::timeline(&state.dir);
    if !past_timeline.is_empty() {
        blocks.extend(render::replay_blocks(&past_timeline, 40));
    }

    let mut guard = ScreenGuard::enter(true)?;
    let mut composer = Composer::new();
    let mut file_index = inputs::FileIndex::new(cwd.clone());
    let mut history = inputs::ProjectHistory::load(&cwd);
    let taken_cmds: Vec<&str> = BUILTIN_COMMANDS.iter().map(|(c, _)| *c).collect();
    let mut trusted_loaded = session::trust(&cwd) == Some(true);
    let mut user_cmds = usercommands::available(&cwd, trusted_loaded, &taken_cmds);

    let mut expanded = false;
    let mut follow_tail = true;
    let mut scroll_from_bottom: usize = 0;
    let mut busy = false;
    let mut busy_since = Instant::now();
    let mut activity_label = String::new();
    let mut queued: Vec<Queued> = Vec::new();
    let mut streaming_text = String::new();
    let mut streaming_thinking = String::new();
    let mut active_group: Option<Vec<CommandEntry>> = None;
    let mut last_reply = String::new();
    let mut last_esc: Option<Instant> = None;
    let mut slam = SlamStage::default();
    let mut status_flash: Option<(String, Instant)> = None;
    let mut last_ctrl_c: Option<Instant> = None;
    let mut last_ctrl_d: Option<Instant> = None;
    let mut shell: Option<ShellJob> = None;
    let mut shell_seq = 0u64;
    let mut oauth_rx: Option<OAuthRx> = None;
    let mut oauth_task: Option<tokio::task::JoinHandle<()>> = None;

    // Search state (`Ctrl+F`)
    let mut search_active = false;
    let mut search_query = String::new();
    let mut search_match_idx: usize = 0;

    // Popup completion state (`/` or `@`)
    let mut popup_cursor: usize = 0;

    // Mouse selection span
    let mut sel_anchor: Option<(usize, usize)> = None;
    let mut sel_end: Option<(usize, usize)> = None;

    // Active onboarding modal chain: Install -> Trust -> Login -> Model
    let mut modal: Option<ActiveModal> = build_initial_onboarding_modal(&cwd, &state.cfg);

    // Sent once the first-run questions are answered: the folder's trust decides what goes with it.
    let mut first = first.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());

    let mut tick_phase: f64 = 0.0;
    let mut last_anim_draw = Instant::now();
    let mut dirty = true;
    let mut log_dirty = true;
    let mut force_clear = true;
    let mut prev_frame: Vec<String> = Vec::new();
    let mut log = LogCache::default();
    let mut rendered_lines_cache: Vec<String> = Vec::new();
    let mut code_snippets_cache: Vec<String> = Vec::new();

    'main: loop {
        if modal.is_none() {
            if let Some(text) = first.take() {
                if session::credentials_problem(&state.cfg).is_some() {
                    composer.put_back(&text, Vec::new());
                } else {
                    history.append(&text);
                    submit_user_message(
                        text.clone(), text, Vec::new(), &mut busy, &mut busy_since, &mut activity_label, &mut blocks,
                        &wiring, &mut queued, &cmd_tx,
                    );
                }
            }
        }

        // 1) Drain async agent worker events cleanly in batch
        while let Ok(ev) = ev_rx.try_recv() {
            dirty = true;
            log_dirty = true;
            match ev {
                WorkerEv::Agent(aev) => match aev {
                    AgentEvent::ModelCall { model, .. } => {
                        activity_label = format!("Calling {model}");
                    }
                    AgentEvent::Stream(sig) => match sig {
                        StreamSignal::TextDelta(d) => {
                            settle_steps(&mut blocks, &mut active_group, &mut streaming_thinking);
                            streaming_text.push_str(&d);
                            activity_label = "Responding".into();
                        }
                        StreamSignal::ReasoningDelta(d) => {
                            streaming_thinking.push_str(&d);
                            activity_label = "Thinking".into();
                        }
                        StreamSignal::ReasoningStart => {
                            activity_label = "Thinking".into();
                        }
                        StreamSignal::ReasoningDone => {
                            if !streaming_thinking.is_empty() {
                                let title = streaming_thinking
                                    .lines()
                                    .find(|l| !l.trim().is_empty())
                                    .unwrap_or("Thinking")
                                    .to_string();
                                blocks.push(LogBlock::Thinking {
                                    title,
                                    body: std::mem::take(&mut streaming_thinking),
                                });
                            }
                        }
                        StreamSignal::TransportFallback(msg) => {
                            streaming_text.clear();
                            log_dirty = true;
                            blocks.push(LogBlock::Note { text: msg, warn: false });
                        }
                        _ => {}
                    },
                    AgentEvent::ToolStart { name, args, .. } => {
                        if !streaming_text.trim().is_empty() {
                            blocks.push(LogBlock::Assistant {
                                text: std::mem::take(&mut streaming_text),
                            });
                        }
                        let cmd = args
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or(&name)
                            .to_string();
                        let desc = args
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        activity_label = if desc.is_empty() { "Running command".into() } else { desc.clone() };
                        let entry = CommandEntry {
                            command: cmd,
                            description: desc,
                            output: String::new(),
                            exit_code: None,
                            done: false,
                        };
                        active_group.get_or_insert_with(Vec::new).push(entry);
                    }
                    AgentEvent::ToolEnd { result, .. } => {
                        let (exit, output) = turns::tool_result(&result);
                        let out_txt = win::truncate_middle(output, 8000, None);
                        if let Some(grp) = active_group.as_mut() {
                            if let Some(last) = grp.last_mut().filter(|e| !e.done) {
                                last.exit_code = exit;
                                last.output = out_txt;
                                last.done = true;
                            }
                        }
                    }
                    AgentEvent::Retry { attempt, max, wait_s, reason } => {
                        activity_label = format!("Retry {attempt}/{max} in {wait_s:.1}s");
                        blocks.push(LogBlock::Note {
                            text: format!("Retry {attempt}/{max}: {reason}"),
                            warn: true,
                        });
                    }
                    AgentEvent::CompactionStart { tokens_before, reason } => {
                        activity_label = "Compacting context".into();
                        blocks.push(LogBlock::Note {
                            text: format!("Compacting context ({} tok, {reason})…", meter::format_tokens(tokens_before)),
                            warn: false,
                        });
                    }
                    AgentEvent::Compaction {
                        tokens_before,
                        estimated_after,
                        error,
                        fallback,
                    } => {
                        let msg = if let Some(err) = error {
                            format!("Compaction error: {err}")
                        } else if fallback {
                            format!(
                                "Compacted context locally ({} -> ~{} tok)",
                                meter::format_tokens(tokens_before),
                                meter::format_tokens(estimated_after)
                            )
                        } else {
                            format!(
                                "Compacted context ({} -> ~{} tok)",
                                meter::format_tokens(tokens_before),
                                meter::format_tokens(estimated_after)
                            )
                        };
                        blocks.push(LogBlock::Note { text: msg, warn: false });
                    }
                    AgentEvent::TranscriptEdit {
                        when,
                        tokens_before,
                        tokens_after_est,
                        ..
                    } => {
                        blocks.push(LogBlock::Note {
                            text: format!(
                                "Transcript edited ({when}): {} -> ~{} tok",
                                meter::format_tokens(tokens_before.unwrap_or(0)),
                                meter::format_tokens(tokens_after_est.unwrap_or(0))
                            ),
                            warn: false,
                        });
                    }
                    AgentEvent::Delivered { text, steered } => {
                        let typed = match queued.iter().position(|q| q.sent == text) {
                            Some(pos) => queued.remove(pos).typed,
                            None => text,
                        };
                        settle_steps(&mut blocks, &mut active_group, &mut streaming_thinking);
                        if !streaming_text.trim().is_empty() {
                            blocks.push(LogBlock::Assistant { text: std::mem::take(&mut streaming_text) });
                        }
                        blocks.push(LogBlock::User { text: typed, images: 0 });
                        if steered {
                            blocks.push(LogBlock::Note { text: "Read while the model was replying.".into(), warn: false });
                        }
                    }
                    _ => {}
                },
                WorkerEv::TurnDone { reply, state: st } => {
                    busy = false;
                    state = *st;
                    settle_steps(&mut blocks, &mut active_group, &mut streaming_thinking);
                    let replied = reply.is_ok() && state.meta.status == "replied";
                    match reply {
                        Ok(rep) => {
                            let final_txt = if !streaming_text.trim().is_empty() {
                                std::mem::take(&mut streaming_text)
                            } else {
                                rep
                            };
                            if !final_txt.trim().is_empty() {
                                last_reply = final_txt.clone();
                                blocks.push(LogBlock::Assistant { text: final_txt });
                            }
                            let elapsed = busy_since.elapsed().as_secs_f64();
                            if elapsed >= 20.0 {
                                slam.trigger(format!("Done in {elapsed:.1}s"));
                            }
                        }
                        Err(err) => {
                            streaming_text.clear();
                            blocks.push(LogBlock::Error { text: err });
                        }
                    }
                    if state.meta.status == "idle" {
                        blocks.push(LogBlock::Note { text: "Interrupted.".into(), warn: true });
                    } else if state.meta.status.starts_with("stopped") {
                        let why = state.meta.finish_summary.as_deref().unwrap_or(&state.meta.status);
                        blocks.push(LogBlock::Note { text: format!("Stopped: {why}"), warn: true });
                    }
                    // What was queued too late for this turn is the next message. After a stop or an error it goes
                    // back to the input instead, so nothing is sent unseen.
                    let pending = take_inbox(&wiring);
                    let waiting = std::mem::take(&mut queued);
                    if !pending.is_empty() {
                        let typed_of = |sent: &str| {
                            waiting.iter().find(|q| q.sent == sent).map_or(sent, |q| q.typed.as_str()).to_string()
                        };
                        let typed = pending.iter().map(|(t, _)| typed_of(t)).collect::<Vec<_>>().join("\n\n");
                        let sent = pending.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("\n\n");
                        let images: Images = pending.into_iter().flat_map(|(_, images)| images).collect();
                        if replied {
                            submit_user_message(
                                sent, typed, images, &mut busy, &mut busy_since, &mut activity_label, &mut blocks,
                                &wiring, &mut queued, &cmd_tx,
                            );
                        } else {
                            blocks.push(LogBlock::Note {
                                text: format!("Not sent: {} · back in the input", style::clip(&turns::label(&typed), 60)),
                                warn: false,
                            });
                            composer.put_back(&typed, images);
                        }
                    }
                }
                WorkerEv::StateSync(st) => {
                    state = *st;
                    if !trusted_loaded && state.cfg.project_instructions == Some(true) {
                        trusted_loaded = true;
                        user_cmds = usercommands::available(&cwd, true, &taken_cmds);
                    }
                }
                WorkerEv::UndoPlan { res, force } => match res {
                    Ok(Some((label, files))) if files.is_empty() => blocks.push(LogBlock::Note {
                        text: format!("No file changes since before “{label}”. /undo again to go further back."),
                        warn: false,
                    }),
                    Ok(Some((label, files))) => {
                        let mut text = format!("Restore the files to how they were before “{label}”:");
                        for (status, path) in files.iter().take(30) {
                            let what = match status.as_str() {
                                "A" => "remove (added)",
                                "D" => "restore (deleted)",
                                _ => "restore",
                            };
                            text.push_str(&format!("\n  {what:<18} {path}"));
                        }
                        if files.len() > 30 {
                            text.push_str(&format!("\n  … {} more", files.len() - 30));
                        }
                        blocks.push(LogBlock::Note { text, warn: false });
                        follow_tail = true;
                        // No first: Enter by habit must not put files back.
                        modal = Some(ActiveModal::Select {
                            title: "Undo these changes?".into(),
                            subtitle: files_text(files.len()),
                            options: vec![
                                SelectOption { label: "No, keep them".into(), hint: "".into(), value: "no".into() },
                                SelectOption { label: "Yes, restore these files".into(), hint: "".into(), value: "yes".into() },
                            ],
                            cursor: 0,
                            kind: ModalKind::ConfirmUndo { force },
                        });
                    }
                    Ok(None) => blocks.push(LogBlock::Note {
                        text: "Nothing to undo in this session.".into(),
                        warn: false,
                    }),
                    Err(e) => blocks.push(LogBlock::Error { text: format!("Undo failed: {e}") }),
                },
                WorkerEv::UndoResult { res } => match res {
                    Ok(Some((_, changed))) => {
                        blocks.push(LogBlock::Note {
                            text: format!(
                                "Undone: {} restored. The model will be told with your next message.",
                                files_text(changed.len())
                            ),
                            warn: false,
                        });
                    }
                    Ok(None) => {
                        blocks.push(LogBlock::Note {
                            text: "Nothing to undo in this session.".into(),
                            warn: false,
                        });
                    }
                    Err(SnapshotError::Conflict(paths)) => {
                        modal = Some(ActiveModal::Select {
                            title: "3-way merge conflict on undo".into(),
                            subtitle: format!("Files also modified manually: {}", paths.join(", ")),
                            options: vec![
                                SelectOption { label: "Cancel undo (keep my manual edits)".into(), hint: "".into(), value: "cancel".into() },
                                SelectOption { label: "Force restore (overwrite manual edits)".into(), hint: "".into(), value: "force".into() },
                            ],
                            cursor: 0,
                            kind: ModalKind::ConflictUndo,
                        });
                    }
                    Err(SnapshotError::Failed(e)) => {
                        blocks.push(LogBlock::Error { text: format!("Undo failed: {e}") });
                    }
                },
                WorkerEv::RewindResult { turn_index, res, state: st } => {
                    state = *st;
                    match res {
                        Ok(done) => {
                            blocks.truncate(screen_cut(&blocks, &done.removed));
                            log.invalidate(blocks.len());
                            blocks.push(LogBlock::Note {
                                text: format!(
                                    "Rewound to before “{}”: the conversation and {}.",
                                    style::clip(&done.removed[0], 60),
                                    files_text(done.files)
                                ),
                                warn: false,
                            });
                            composer.put_back(&done.text, Vec::new());
                        }
                        Err(SnapshotError::Conflict(paths)) => {
                            modal = Some(ActiveModal::Select {
                                title: "3-way merge conflict on rewind".into(),
                                subtitle: format!("Manual edits conflict in: {}", paths.join(", ")),
                                options: vec![
                                    SelectOption { label: "Cancel rewind".into(), hint: "".into(), value: "cancel".into() },
                                    SelectOption { label: "Force rewind (overwrite manual edits)".into(), hint: "".into(), value: "force".into() },
                                ],
                                cursor: 0,
                                kind: ModalKind::ConflictRewind { turn_index },
                            });
                        }
                        Err(SnapshotError::Failed(e)) => {
                            blocks.push(LogBlock::Error { text: format!("Rewind failed: {e}") });
                        }
                    }
                }
                WorkerEv::Opened { res, forked } => match res {
                    Ok(st) => {
                        state = *st;
                        if !forked {
                            blocks = vec![banner(&state)];
                            blocks.extend(render::replay_blocks(&export::timeline(&state.dir), 40));
                            log.invalidate(0);
                            last_reply.clear();
                        }
                        let mut text = format!("Switched to session {}", state.session_id);
                        if state.cwd != cwd {
                            cwd = state.cwd.clone();
                            file_index.set_cwd(cwd.clone());
                            history = inputs::ProjectHistory::load(&cwd);
                            text.push_str(&format!(". Commands and @ files are from {} now.", cwd.display()));
                        }
                        trusted_loaded = state.cfg.project_instructions == Some(true);
                        user_cmds = usercommands::available(&cwd, trusted_loaded, &taken_cmds);
                        follow_tail = true;
                        blocks.push(LogBlock::Note { text, warn: false });
                    }
                    Err(e) => {
                        blocks.push(LogBlock::Error { text: format!("Session action failed: {e}") });
                    }
                },
                WorkerEv::Note { text, warn } => {
                    blocks.push(LogBlock::Note { text, warn });
                }
            }
        }

        // Drain completed ChatGPT OAuth background flow if active
        if let Some(rx) = oauth_rx.as_mut() {
            match rx.try_recv() {
                Ok((onboarding, res)) => {
                    oauth_rx = None;
                    oauth_task = None;
                    dirty = true;
                    log_dirty = true;
                    if matches!(modal, Some(ActiveModal::OAuthWaiting { .. })) {
                        modal = None;
                    }
                    match res {
                        Ok((acct, _)) => {
                            blocks.push(LogBlock::Note {
                                text: format!(
                                    "Signed in with ChatGPT ({}).",
                                    acct["email"].as_str().unwrap_or("ok")
                                ),
                                warn: false,
                            });
                            let route = Route::chatgpt(&state.cfg);
                            switch_to(route, true, &mut state, &cmd_tx, &mut blocks);
                            if onboarding {
                                modal = Some(build_model_modal(&state, true));
                            }
                        }
                        Err(e) => {
                            blocks.push(LogBlock::Error { text: e.to_string() });
                            if onboarding {
                                modal = Some(build_login_modal(
                                    true,
                                    Some("ChatGPT sign-in failed or timed out — try again or use an API key"),
                                ));
                            }
                        }
                    }
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    oauth_rx = None;
                    oauth_task = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
        }

        if let Some(job) = shell.as_mut() {
            let (exit, changed) = job.poll(&mut blocks);
            if let Some(at) = changed {
                log.invalidate(at);
                log_dirty = true;
            }
            if let Some(code) = exit {
                if job.shared {
                    let output = win::truncate_middle(&job.lines.join("\n"), 16_000, None);
                    let note = turns::shell_note(&cwd, &job.command, &output, code);
                    let _ = cmd_tx.send(WorkerCmd::ShareShellNote(note));
                }
                shell = None;
                dirty = true;
            }
        }

        // 2) Render conversation log + overlay + input area onto alternate screen
        let (cw_u, ch_u) = terminal::size().unwrap_or((100, 32));
        let cols = (cw_u as usize).max(24);
        let rows = (ch_u as usize).max(10);

        let flash_active = status_flash
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() < FLASH);
        if status_flash.is_some() && !flash_active {
            status_flash = None;
            dirty = true;
        }

        force_clear |= std::mem::take(&mut guard.repaint);
        let cur_key = (cols, expanded, thinking_mode.clone(), pal.is_dark);
        if log_dirty || cur_key != log.key || blocks.len() != log.starts.len() {
            log_dirty = false;
            dirty = true;
            if cur_key != log.key {
                force_clear |= cur_key.0 != log.key.0;
                log.invalidate(0);
                log.key = cur_key;
            }
            log.update(&blocks, &pal);

            code_snippets_cache = log.snippets.clone();
            let mut all_lines = log.lines.clone();
            if let Some(grp) = &active_group {
                all_lines.extend(render::render_block(
                    &LogBlock::CommandGroup { items: grp.clone() },
                    cols,
                    expanded,
                    &thinking_mode,
                    &pal,
                    &mut code_snippets_cache,
                ));
            }
            if !streaming_thinking.is_empty() && thinking_mode != "off" {
                let preview_t = streaming_thinking.lines().last().unwrap_or("Thinking");
                all_lines.push(format!(
                    "  {}\x1b[3m· {}\x1b[0m{}",
                    style::fg(pal.dim),
                    style::clip(preview_t, cols.saturating_sub(6)),
                    style::reset()
                ));
            }
            if !streaming_text.is_empty() {
                all_lines.extend(render::render_block(
                    &LogBlock::Assistant { text: streaming_text.clone() },
                    cols,
                    expanded,
                    &thinking_mode,
                    &pal,
                    &mut code_snippets_cache,
                ));
            }
            rendered_lines_cache = all_lines;
        }
        let all_lines = &rendered_lines_cache;

        // Build bottom chrome rows (slam + activity + queue + popup + composer + footer)
        let mut chrome: Vec<String> = Vec::new();
        if slam.active {
            chrome.extend(slam.render(cols, &pal));
        }
        if busy {
            let secs = busy_since.elapsed().as_secs();
            let txt = format!("● {activity_label}… ({secs}s)");
            let shim = meter::shimmer(&txt, tick_phase, pal.muted, pal.accent);
            let hint = if !expanded { "  Esc interrupt · Ctrl+O expand" } else { "  Esc interrupt" };
            chrome.push(format!(
                "  {shim}{hint_c}{hint}{}",
                style::reset(),
                hint_c = style::fg(pal.dim)
            ));
        }
        if shell.is_some() {
            chrome.push(format!("  {}! command running  Esc stops it{}", style::fg(pal.warn), style::reset()));
        }
        for q in &queued {
            chrome.push(format!(
                "  {}↳ queued: {}{}",
                style::fg(pal.warn),
                style::clip(&q.typed.replace('\n', " "), cols.saturating_sub(14)),
                style::reset()
            ));
        }

        // Autocomplete popup rows (`/` slash commands or `@` files)
        let completions = current_completions(&composer, &user_cmds, &mut file_index);
        let max_menu = (rows / 4).clamp(1, 8);
        if !completions.is_empty() && modal.is_none() {
            if popup_cursor >= completions.len() {
                popup_cursor = 0;
            }
            let max_show = max_menu.min(completions.len());
            let win_start = popup_cursor.saturating_sub(max_show / 2).min(completions.len().saturating_sub(max_show));
            for (rel_i, (item, desc)) in completions.iter().enumerate().skip(win_start).take(max_show) {
                let sel = rel_i == popup_cursor;
                let line_txt = if desc.is_empty() {
                    item.clone()
                } else {
                    format!("{item:<18}  {desc}")
                };
                if sel {
                    let clip_s = style::clip(&line_txt, cols.saturating_sub(6));
                    let pad = " ".repeat(cols.saturating_sub(4 + style::str_width(&clip_s)));
                    chrome.push(format!(
                        "  {}{}{clip_s}{pad}{}",
                        style::bg(pal.surface),
                        style::fg(pal.accent),
                        style::reset()
                    ));
                } else {
                    chrome.push(format!(
                        "  {}{}{}",
                        style::fg(pal.muted),
                        style::clip(&line_txt, cols.saturating_sub(4)),
                        style::reset()
                    ));
                }
            }
        }

        // Soft-wrap composer paragraphs up to 12 visual rows (matching upstream Dimension(min=1, max=12))
        let comp_body_w = cols.saturating_sub(4).max(10);
        let (wrapped_comp, cur_vrow, cur_vcol) =
            wrap_composer_lines(&composer.text, composer.cursor, comp_body_w);
        let max_comp = (rows / 3).clamp(1, 12);
        let comp_vis_count = wrapped_comp.len().min(max_comp);
        let comp_win_start = if cur_vrow < max_comp {
            0
        } else {
            (cur_vrow + 1).saturating_sub(max_comp)
        }
        .min(wrapped_comp.len().saturating_sub(comp_vis_count));

        let mut search_status: Option<String> = None;
        if search_active {
            let matches = find_lines(all_lines, &search_query);
            let count_info = if matches.is_empty() {
                if search_query.is_empty() {
                    "type to search".into()
                } else {
                    "no match".into()
                }
            } else {
                format!("{} of {}", (search_match_idx % matches.len()) + 1, matches.len())
            };
            search_status = Some(count_info);
        }

        let mut comp_top_row_offset: Option<usize> = None;
        if let Some(m) = &modal {
            chrome.extend(render_modal(m, cols, &pal));
        } else {
            let is_shell = composer.text.trim_start().starts_with('!');
            let rule_rgb = if is_shell { pal.warn } else { pal.rule };
            let full_rule = format!("{}{}{}", style::fg(rule_rgb), "─".repeat(cols), style::reset());
            chrome.push(full_rule.clone());
            if search_active {
                chrome.push(format!(
                    "  {}⌕ {}search: {}{search_query}{}█",
                    style::fg(pal.accent),
                    style::fg(pal.dim),
                    style::fg(pal.text),
                    style::reset(),
                ));
            } else {
                comp_top_row_offset = Some(chrome.len());
                for (vi, line) in wrapped_comp
                    .iter()
                    .enumerate()
                    .skip(comp_win_start)
                    .take(comp_vis_count)
                {
                    let pfx = if vi == 0 {
                        if composer.vim_enabled && composer.vim_normal {
                            "N› "
                        } else if is_shell {
                            "! "
                        } else {
                            "› "
                        }
                    } else {
                        "  "
                    };
                    let body = if composer.text.is_empty() {
                        let ph = if busy {
                            "Write to the model; it reads this before its next step"
                        } else {
                            "Ask anything · / commands · @ files"
                        };
                        format!("{}{}{}", style::fg(pal.dim), style::clip(ph, comp_body_w), style::reset())
                    } else {
                        line.clone()
                    };
                    let pfx_color = if is_shell && vi == 0 { pal.warn } else { pal.accent };
                    chrome.push(format!(
                        "  {}{pfx}{}{body}{}",
                        style::fg(pfx_color),
                        style::fg(pal.text),
                        style::reset()
                    ));
                }
            }
            chrome.push(full_rule);
            if state.cfg.status_line {
                let flash_msg = status_flash
                    .as_ref()
                    .filter(|(_, at)| at.elapsed() < FLASH)
                    .map(|(m, _)| m.as_str());
                let foot = format_footer(
                    cols,
                    &state,
                    &composer,
                    busy,
                    slam.active,
                    flash_msg,
                    search_status.as_deref(),
                    &bar_style,
                    &pal,
                );
                chrome.push(foot);
            }
        }

        if chrome.len() > rows {
            chrome.truncate(rows);
        }
        let log_height = rows.saturating_sub(chrome.len());
        let max_scroll = all_lines.len().saturating_sub(log_height);
        if follow_tail {
            scroll_from_bottom = 0;
        } else {
            scroll_from_bottom = scroll_from_bottom.min(max_scroll);
        }
        let view_start = max_scroll.saturating_sub(scroll_from_bottom);
        let view_end = (view_start + log_height).min(all_lines.len());

        let anim_due = (busy || slam.active) && last_anim_draw.elapsed() >= Duration::from_millis(80);
        // Row-diff paint only when UI/stream changed or animation tick due
        if dirty || force_clear || anim_due {
            dirty = false;
            last_anim_draw = Instant::now();

            let sel_range = match (sel_anchor, sel_end) {
                (Some(a), Some(b)) => Some((a.0.min(b.0), a.0.max(b.0))),
                _ => None,
            };

            let mut frame_rows: Vec<String> = Vec::with_capacity(rows);
            for row_i in 0..log_height {
                let line_idx = view_start + row_i;
                if line_idx < view_end {
                    let mut line_s = all_lines[line_idx].clone();
                    if let Some((slo, shi)) = sel_range {
                        if line_idx >= slo && line_idx <= shi {
                            let plain = style::clean_text(&line_s);
                            let padded = format!(
                                "{plain}{}",
                                " ".repeat(cols.saturating_sub(style::str_width(&plain)))
                            );
                            line_s = format!("{}{padded}{}", style::bg(pal.surface), style::reset());
                        }
                    } else if search_active && !search_query.is_empty() {
                        let plain = style::clean_text(&line_s);
                        if plain.to_ascii_lowercase().contains(&search_query.to_ascii_lowercase()) {
                            line_s = format!("{}{}{}", style::bg(pal.surface), line_s, style::reset());
                        }
                    }
                    frame_rows.push(style::clip_ansi(&line_s, cols));
                } else {
                    frame_rows.push(String::new());
                }
            }
            for c_line in &chrome {
                frame_rows.push(style::clip_ansi(c_line, cols));
            }
            while frame_rows.len() < rows {
                frame_rows.push(String::new());
            }

            let mut out = io::stdout();
            let _ = write!(out, "\x1b[?2026h");
            let _ = queue!(out, cursor::Hide);
            if force_clear {
                let _ = queue!(out, terminal::Clear(ClearType::All));
                prev_frame.clear();
                force_clear = false;
            }
            for (r, row_str) in frame_rows.iter().enumerate().take(rows) {
                if prev_frame.get(r) != Some(row_str) {
                    let _ = queue!(
                        out,
                        cursor::MoveTo(0, r as u16),
                        terminal::Clear(ClearType::UntilNewLine)
                    );
                    let _ = write!(out, "{row_str}");
                }
            }
            prev_frame = frame_rows;

            if modal.is_none() && !search_active {
                if let Some(comp_off) = comp_top_row_offset {
                    let comp_top_row = log_height + comp_off;
                    if cur_vrow >= comp_win_start && cur_vrow < comp_win_start + comp_vis_count {
                        let target_r = (comp_top_row + (cur_vrow - comp_win_start)).min(rows.saturating_sub(1)) as u16;
                        let target_c = (4 + cur_vcol).min(cols.saturating_sub(1)) as u16;
                        let _ = queue!(out, cursor::MoveTo(target_c, target_r), cursor::Show);
                    }
                }
            }
            let _ = write!(out, "\x1b[?2026l");
            let _ = out.flush();
        }

        // 3) Advance animation / batch-drain all queued keyboard, mouse & resize events
        let wait_ms = if busy || slam.active { 8 } else { 20 };
        tick_phase += 0.06;
        slam.tick();

        if event::poll(Duration::from_millis(wait_ms))? {
            let mut drained = 0usize;
            loop {
                if drained > 0 && (drained >= 64 || !event::poll(Duration::ZERO)?) {
                    break;
                }
                drained += 1;
                match event::read()? {
                Event::Resize(_, _) => {
                    dirty = true;
                    log_dirty = true;
                    force_clear = true;
                }
                Event::Paste(pasted) => {
                    dirty = true;
                    match modal.as_mut() {
                        Some(ActiveModal::SecretInput { buf, .. } | ActiveModal::PlaceInput { buf, .. }) => {
                            buf.push_str(pasted.trim());
                        }
                        None => composer.insert_paste(&pasted),
                        _ => {}
                    }
                }
                Event::Mouse(me) => match me.kind {
                    MouseEventKind::ScrollUp => {
                        dirty = true;
                        follow_tail = false;
                        scroll_from_bottom = (scroll_from_bottom + 3).min(max_scroll);
                    }
                    MouseEventKind::ScrollDown => {
                        dirty = true;
                        scroll_from_bottom = scroll_from_bottom.saturating_sub(3);
                        if scroll_from_bottom == 0 {
                            follow_tail = true;
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        dirty = true;
                        let r = me.row as usize;
                        if r < log_height && view_start + r < view_end {
                            sel_anchor = Some((view_start + r, me.column as usize));
                            sel_end = sel_anchor;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        let r = (me.row as usize).min(log_height.saturating_sub(1));
                        if sel_anchor.is_some() && view_start + r < all_lines.len() {
                            dirty = true;
                            sel_end = Some((view_start + r, me.column as usize));
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        if let (Some(a), Some(b)) = (sel_anchor.take(), sel_end.take()) {
                            dirty = true;
                            let (lo, hi) = if a.0 <= b.0 { (a.0, b.0) } else { (b.0, a.0) };
                            if hi > lo || (b.1.abs_diff(a.1) >= 2) {
                                let picked: Vec<String> = (lo..=hi.min(all_lines.len().saturating_sub(1)))
                                    .map(|idx| strip_log_gutter(&style::clean_text(&all_lines[idx])))
                                    .collect();
                                let clip_txt = picked.join("\n");
                                if !clip_txt.trim().is_empty() && clipboard::copy_text(&clip_txt).is_ok() {
                                    status_flash = Some((format!("Copied {} chars", clip_txt.chars().count()), Instant::now()));
                                }
                            }
                        }
                    }
                    _ => {}
                },
                Event::Key(ke) if ke.kind == KeyEventKind::Press || ke.kind == KeyEventKind::Repeat => {
                    dirty = true;
                    let ctrl_c = ke.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(ke.code, KeyCode::Char('c') | KeyCode::Char('C'));
                    if let Some(m) = modal.take() {
                        let ke = if ctrl_c { KeyEvent::from(KeyCode::Esc) } else { ke };
                        match handle_modal_key(
                            m,
                            ke,
                            &mut theme_mode,
                            &mut thinking_mode,
                            &mut pal,
                            &mut state,
                            &cwd,
                            &cmd_tx,
                            &mut blocks,
                            &mut oauth_rx,
                            &mut oauth_task,
                        )
                        .await
                        {
                            ModalAction::Keep(m2) => modal = Some(m2),
                            ModalAction::Close => {}
                            ModalAction::InsertComposer(txt) => {
                                composer.insert_str(&txt);
                            }
                        }
                        continue;
                    }

                    if search_active {
                        match ke.code {
                            _ if ctrl_c || ke.code == KeyCode::Esc => {
                                search_active = false;
                                continue;
                            }
                            KeyCode::Enter | KeyCode::Up => search_match_idx += 1,
                            KeyCode::Down => search_match_idx = search_match_idx.saturating_sub(1),
                            KeyCode::Backspace => {
                                search_query.pop();
                                search_match_idx = 0;
                            }
                            KeyCode::Char(c) if !ke.modifiers.contains(KeyModifiers::CONTROL) => {
                                search_query.push(c);
                                search_match_idx = 0;
                            }
                            _ => continue,
                        }
                        let matches = find_lines(all_lines, &search_query);
                        if !matches.is_empty() {
                            search_match_idx %= matches.len();
                            let target = matches[search_match_idx];
                            follow_tail = false;
                            scroll_from_bottom = all_lines.len().saturating_sub(target + log_height / 2).min(max_scroll);
                        }
                        continue;
                    }

                    // Worked out again for each key: several may arrive in one frame.
                    let completions = current_completions(&composer, &user_cmds, &mut file_index);
                    if popup_cursor >= completions.len() {
                        popup_cursor = 0;
                    }

                    // Global shortcuts
                    if ke.modifiers.contains(KeyModifiers::CONTROL) {
                        match ke.code {
                            KeyCode::Char('d') | KeyCode::Char('D') => {
                                if !composer.text.is_empty() {
                                    composer.delete_forward();
                                } else if busy && last_ctrl_d.is_none_or(|t| t.elapsed() > FLASH) {
                                    last_ctrl_d = Some(Instant::now());
                                    status_flash = Some((
                                        "The model is working: Esc stops it · Ctrl+D again stops it and quits".into(),
                                        Instant::now(),
                                    ));
                                } else {
                                    break 'main;
                                }
                                continue;
                            }
                            KeyCode::Char('c') | KeyCode::Char('C') => {
                                if let Some(job) = &shell {
                                    job.cancel.store(true, Ordering::SeqCst);
                                } else if busy {
                                    cancel.store(true, Ordering::SeqCst);
                                } else if !composer.text.is_empty() {
                                    composer.clear();
                                } else if last_ctrl_c.is_some_and(|t| t.elapsed() < FLASH) {
                                    break 'main;
                                } else {
                                    last_ctrl_c = Some(Instant::now());
                                    status_flash = Some(("Press Ctrl+C again to quit".into(), Instant::now()));
                                }
                                continue;
                            }
                            KeyCode::Char('o') | KeyCode::Char('O') => {
                                expanded = !expanded;
                                continue;
                            }
                            KeyCode::Char('f') | KeyCode::Char('F') => {
                                search_active = true;
                                search_query.clear();
                                search_match_idx = 0;
                                continue;
                            }
                            KeyCode::Char('l') | KeyCode::Char('L') => {
                                force_clear = true;
                                log.invalidate(0);
                                log_dirty = true;
                                continue;
                            }
                            KeyCode::Char('r') | KeyCode::Char('R') => {
                                let all: Vec<String> = history.ordered().into_iter().map(|e| e.text).collect();
                                modal = Some(ActiveModal::ReverseHistory {
                                    query: String::new(),
                                    matches: all,
                                    cursor: 0,
                                });
                                continue;
                            }
                            KeyCode::Char('g') | KeyCode::Char('G') => {
                                // Open $VISUAL / $EDITOR / notepad.exe cleanly after pausing alternate screen
                                let tmp = win::home_dir().join("scratch").join("draft.md");
                                let _ = fs::create_dir_all(tmp.parent().unwrap());
                                let _ = fs::write(&tmp, &composer.text);
                                match guard.suspend(|| open_in_editor(&tmp)) {
                                    Ok(()) => {
                                        if let Ok(edited) = fs::read_to_string(&tmp) {
                                            let edited = edited.replace("\r\n", "\n");
                                            composer.set_text(edited.trim_end_matches('\n').to_string());
                                        }
                                    }
                                    Err(e) => blocks.push(LogBlock::Error { text: e }),
                                }
                                continue;
                            }
                            KeyCode::Char('v') | KeyCode::Char('V') => {
                                paste_clipboard(&mut composer, state.cfg.image_max_bytes, &mut blocks);
                                continue;
                            }
                            KeyCode::Char('w') | KeyCode::Char('W') => {
                                composer.delete_word_back();
                                continue;
                            }
                            KeyCode::Char('j') | KeyCode::Char('J') => {
                                composer.insert_str("\n");
                                continue;
                            }
                            _ => {}
                        }
                    }

                    if ke.modifiers.contains(KeyModifiers::ALT) && matches!(ke.code, KeyCode::Char('p') | KeyCode::Char('P')) {
                        if busy {
                            status_flash = Some(("Alt+P works once the model is done (Esc stops it)".into(), Instant::now()));
                        } else {
                            modal = Some(build_model_modal(&state, false));
                        }
                        continue;
                    }

                    // Page scroll & Esc
                    match ke.code {
                        KeyCode::PageUp => {
                            follow_tail = false;
                            scroll_from_bottom = (scroll_from_bottom + (log_height / 2).max(1)).min(max_scroll);
                            continue;
                        }
                        KeyCode::PageDown => {
                            scroll_from_bottom = scroll_from_bottom.saturating_sub((log_height / 2).max(1));
                            if scroll_from_bottom == 0 {
                                follow_tail = true;
                            }
                            continue;
                        }
                        KeyCode::Esc => {
                            if !completions.is_empty() {
                                composer.menu_closed_at = Some(composer.text.clone());
                            } else if let Some(job) = &shell {
                                job.cancel.store(true, Ordering::SeqCst);
                            } else if busy {
                                cancel.store(true, Ordering::SeqCst);
                                last_esc = None;
                            } else if composer.vim_enabled && !composer.vim_normal {
                                composer.vim_normal = true;
                            } else if last_esc.take().is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                                if composer.text.is_empty() {
                                    modal = Some(build_rewind_modal(&state.dir, &cwd));
                                } else {
                                    composer.clear();
                                }
                            } else {
                                last_esc = Some(Instant::now());
                                let what = if composer.text.is_empty() { "to rewind" } else { "to clear the input" };
                                status_flash = Some((format!("Esc again {what}"), Instant::now()));
                            }
                            continue;
                        }
                        _ => {}
                    }

                    // Autocomplete popup accept / move
                    if !completions.is_empty() {
                        match ke.code {
                            KeyCode::Up => {
                                popup_cursor = popup_cursor.saturating_sub(1);
                                continue;
                            }
                            KeyCode::Down => {
                                popup_cursor = (popup_cursor + 1).min(completions.len() - 1);
                                continue;
                            }
                            KeyCode::Tab => {
                                apply_completion(&mut composer, &completions[popup_cursor].0);
                                popup_cursor = 0;
                                continue;
                            }
                            KeyCode::Enter if !ke.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                                let picked = completions[popup_cursor].0.clone();
                                if composer.text.starts_with('/') && composer.text.trim() != picked {
                                    apply_completion(&mut composer, &picked);
                                    popup_cursor = 0;
                                    continue;
                                }
                                if composer.active_at_query().is_some() {
                                    apply_completion(&mut composer, &picked);
                                    popup_cursor = 0;
                                    continue;
                                }
                            }
                            _ => {}
                        }
                    }

                    // Vim normal-mode navigation if enabled
                    if composer.vim_enabled && composer.vim_normal {
                        match ke.code {
                            KeyCode::Char('i') => composer.vim_normal = false,
                            KeyCode::Char('a') => {
                                composer.move_right();
                                composer.vim_normal = false;
                            }
                            KeyCode::Char('h') => composer.move_left(),
                            KeyCode::Char('l') => composer.move_right(),
                            KeyCode::Char('0') => composer.cursor = 0,
                            KeyCode::Char('$') => composer.cursor = composer.text.len(),
                            KeyCode::Char('x') => {
                                composer.move_right();
                                composer.backspace();
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Standard composer editing
                    match ke.code {
                        KeyCode::Enter if ke.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                            composer.insert_str("\n");
                        }
                        KeyCode::Enter if composer.text[..composer.cursor].ends_with('\\') => {
                            composer.backspace();
                            composer.insert_str("\n");
                        }
                        KeyCode::Enter => {
                            let (raw_text, mut imgs) = composer.clear_and_take();
                            let trimmed = raw_text.trim();
                            if trimmed.is_empty() && imgs.is_empty() {
                                continue;
                            }
                            // Handle !cmd / !!cmd local shell commands cleanly
                            if let Some(rest) = trimmed.strip_prefix('!') {
                                let (shared, cmd_line) = if let Some(c) = rest.strip_prefix('!') {
                                    (false, c.trim())
                                } else {
                                    (true, rest.trim())
                                };
                                if shell.is_some() {
                                    composer.put_back(trimmed, imgs);
                                    status_flash = Some(("A command is still running: Esc stops it".into(), Instant::now()));
                                } else if !cmd_line.is_empty() {
                                    shell_seq += 1;
                                    blocks.push(LogBlock::ShellRun {
                                        id: shell_seq,
                                        command: cmd_line.to_string(),
                                        shared,
                                        lines: Vec::new(),
                                        exit_code: None,
                                    });
                                    shell = Some(ShellJob::start(shell_seq, cmd_line.to_string(), shared, &cwd));
                                    history.append(trimmed);
                                    follow_tail = true;
                                }
                                continue;
                            }

                            // Handle /slash commands and custom usercommands
                            if trimmed.starts_with('/') {
                                let name = trimmed.split(' ').next().unwrap_or("").to_ascii_lowercase();
                                if (busy || shell.is_some()) && WAITS_FOR_TURN.contains(&name.as_str()) {
                                    let what = if busy { "the model" } else { "the command" };
                                    blocks.push(LogBlock::Note {
                                        text: format!(
                                            "{name} runs once {what} is done; it is back in the input (Esc stops {what})."
                                        ),
                                        warn: false,
                                    });
                                    composer.put_back(trimmed, imgs);
                                    composer.menu_closed_at = Some(composer.text.clone());
                                    continue;
                                }
                                let action = handle_slash_command(
                                    trimmed,
                                    &user_cmds,
                                    &mut state,
                                    &cwd,
                                    &last_reply,
                                    &code_snippets_cache,
                                    &mut expanded,
                                    &mut theme_mode,
                                    &mut thinking_mode,
                                    &mut pal,
                                    &mut guard,
                                    &mut composer,
                                    &cmd_tx,
                                    &mut blocks,
                                    &mut modal,
                                )
                                .await;
                                follow_tail = true;
                                match action {
                                    SlashOutcome::Quit => break 'main,
                                    SlashOutcome::Handled => continue,
                                    SlashOutcome::PromptUserCmd(expanded_prompt) => {
                                        history.append(trimmed);
                                        submit_user_message(
                                            expanded_prompt, trimmed.to_string(), imgs, &mut busy, &mut busy_since,
                                            &mut activity_label, &mut blocks, &wiring, &mut queued, &cmd_tx,
                                        );
                                        continue;
                                    }
                                }
                            }

                            // Handle CLI commands mistakenly typed into the interactive prompt
                            if trimmed.eq_ignore_ascii_case("freehand login")
                                || trimmed.eq_ignore_ascii_case("login")
                            {
                                modal = Some(build_login_modal(
                                    false,
                                    Some("Opened /login (inside the prompt, slash commands start with `/`)"),
                                ));
                                continue;
                            }
                            if trimmed.eq_ignore_ascii_case("freehand install") {
                                modal = Some(build_install_modal());
                                continue;
                            }

                            // Guard against unauthenticated sends before opening a network request
                            if !busy && session::credentials_problem(&state.cfg).is_some() {
                                composer.put_back(&raw_text, imgs);
                                blocks.push(LogBlock::Note {
                                    text: "No active login or API key configured yet — choose a provider below to continue."
                                        .into(),
                                    warn: true,
                                });
                                modal = Some(build_login_modal(
                                    true,
                                    Some("Sign in with ChatGPT OAuth or paste an API key (your draft is preserved)"),
                                ));
                                continue;
                            }

                            // Normal user message (with automatic image extraction from paths)
                            log_dirty = true;
                            let (cleaned_txt, found_imgs, img_notes) =
                                inputs::find_images(&raw_text, &cwd, state.cfg.image_max_bytes);
                            for n in img_notes {
                                blocks.push(LogBlock::Note { text: n, warn: true });
                            }
                            imgs.extend(found_imgs);
                            history.append(&raw_text);
                            follow_tail = true;
                            submit_user_message(
                                cleaned_txt.clone(), cleaned_txt, imgs, &mut busy, &mut busy_since,
                                &mut activity_label, &mut blocks, &wiring, &mut queued, &cmd_tx,
                            );
                        }
                        KeyCode::Backspace => composer.backspace(),
                        KeyCode::Delete => composer.delete_forward(),
                        KeyCode::Left => composer.move_left(),
                        KeyCode::Right => composer.move_right(),
                        KeyCode::Home => composer.cursor = 0,
                        KeyCode::End => composer.cursor = composer.text.len(),
                        KeyCode::Up if composer.text.is_empty() && !queued.is_empty() => {
                            match take_back(&wiring, &mut queued) {
                                Some((text, images)) => composer.put_back(&text, images),
                                None => status_flash = Some(("The model has read it already".into(), Instant::now())),
                            }
                        }
                        KeyCode::Up => {
                            if !composer.move_line_up() {
                                let entries = history.ordered();
                                if !entries.is_empty() {
                                    let idx = match composer.history_idx {
                                        None => {
                                            composer.draft_saved = composer.text.clone();
                                            0
                                        }
                                        Some(i) => (i + 1).min(entries.len() - 1),
                                    };
                                    composer.history_idx = Some(idx);
                                    composer.text = entries[idx].text.clone();
                                    composer.cursor = composer.text.len();
                                }
                            }
                        }
                        KeyCode::Down => {
                            if !composer.move_line_down() {
                                let entries = history.ordered();
                                if let Some(idx) = composer.history_idx {
                                    if idx == 0 {
                                        composer.history_idx = None;
                                        composer.text = std::mem::take(&mut composer.draft_saved);
                                        composer.cursor = composer.text.len();
                                    } else {
                                        composer.history_idx = Some(idx - 1);
                                        composer.text = entries[idx - 1].text.clone();
                                        composer.cursor = composer.text.len();
                                    }
                                }
                            }
                        }
                        KeyCode::Char('?') if composer.text.is_empty() => {
                            let card = render::shortcuts_card();
                            if matches!(blocks.last(), Some(LogBlock::Note { text, .. }) if text == card) {
                                blocks.pop();
                                log.invalidate(blocks.len());
                            } else {
                                blocks.push(LogBlock::Note { text: card.into(), warn: false });
                            }
                            follow_tail = true;
                        }
                        KeyCode::Char(c) if !ke.modifiers.contains(KeyModifiers::CONTROL) => {
                            let mut buf = [0u8; 4];
                            composer.insert_str(c.encode_utf8(&mut buf));
                            popup_cursor = 0;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            }
        }
    }

    if let Some(h) = oauth_task.take() {
        h.abort();
    }
    // The process ends right after this, so what is still running is stopped, and the turn saved, first.
    if let Some(job) = shell.take() {
        job.cancel.store(true, Ordering::SeqCst);
        let _ = tokio::time::timeout(Duration::from_secs(3), job.exit_rx).await;
    }
    if busy {
        cancel.store(true, Ordering::SeqCst);
        let ended = async { while !matches!(ev_rx.recv().await, Some(WorkerEv::TurnDone { .. }) | None) {} };
        let _ = tokio::time::timeout(Duration::from_secs(10), ended).await;
    }
    guard.final_scrollback = rendered_lines_cache;
    drop(guard);
    println!(
        "\nSession saved · `freehand -c` resumes here (or `--resume {}`)",
        state.session_id
    );
    Ok(0)
}

/// Starts a turn, or queues the message when one is running. `typed` is what the person wrote, `text` what the model
/// gets.
#[allow(clippy::too_many_arguments)]
fn submit_user_message(
    text: String,
    typed: String,
    images: Images,
    busy: &mut bool,
    busy_since: &mut Instant,
    activity_label: &mut String,
    blocks: &mut Vec<LogBlock>,
    wiring: &Wiring,
    queued: &mut Vec<Queued>,
    cmd_tx: &mpsc::UnboundedSender<WorkerCmd>,
) {
    if *busy {
        if images.is_empty() && !text.trim().is_empty() {
            wiring.steer_tx.lock().unwrap().push(text.clone());
        }
        wiring.inbox.lock().unwrap().push_back((text.clone(), images));
        queued.push(Queued { sent: text, typed });
        return;
    }
    blocks.push(LogBlock::User { text: typed, images: images.len() });
    *busy = true;
    *busy_since = Instant::now();
    *activity_label = "Thinking".into();
    let _ = cmd_tx.send(WorkerCmd::RunTurn { text, images });
}

/// Ctrl+V: the image or image files on the clipboard, else its text.
fn paste_clipboard(composer: &mut Composer, max_bytes: usize, blocks: &mut Vec<LogBlock>) {
    let prepared: Vec<Result<inputs::NamedImage, String>> = match clipboard::read_image() {
        Some(clipboard::ClipboardImage::Bitmap(png)) => {
            vec![attachments::prepare(&png, max_bytes).map(|data| ("clipboard.png".to_string(), data))]
        }
        Some(clipboard::ClipboardImage::Files(files)) => {
            let room = inputs::MAX_IMAGES_PER_MSG.saturating_sub(composer.images.len());
            if files.len() > room {
                blocks.push(LogBlock::Note {
                    text: format!("A message takes {} images; the rest were left out.", inputs::MAX_IMAGES_PER_MSG),
                    warn: true,
                });
            }
            files.iter().take(room).map(|p| inputs::load_image(p, max_bytes)).collect()
        }
        None => {
            if let Some(text) = clipboard::read_text() {
                composer.insert_paste(&text);
            }
            return;
        }
    };
    for image in prepared {
        match image {
            Ok((name, data)) => {
                composer.attach_image(name, data);
            }
            Err(e) => blocks.push(LogBlock::Error { text: e }),
        }
    }
}

/// Switches the session to `route` and, if it can be used, saves it as the default. `new_service`: a service was
/// chosen, not only a model.
fn switch_to(
    route: Route,
    new_service: bool,
    state: &mut SharedAgentState,
    cmd_tx: &mpsc::UnboundedSender<WorkerCmd>,
    blocks: &mut Vec<LogBlock>,
) {
    let before = state.cfg.clone();
    let fit = session::model_changes(&route.model, &route.api_base, &before.reasoning_effort);
    route.apply(&mut state.cfg);
    state.cfg.reasoning_effort = fit.fitted_effort.clone();
    state.cfg.context_window = fit.context_window;
    let warning = match session::credentials_problem(&state.cfg) {
        Some(problem) => Some(format!("{problem}. This choice is not saved as the default.")),
        None => routes::save_default(&before, &route, new_service)
            .unwrap_or_else(|e| Some(format!("Not saved as the default: {e}"))),
    };
    if let Some(text) = warning {
        blocks.push(LogBlock::Note { text, warn: true });
    }
    let _ = cmd_tx.send(WorkerCmd::SwitchModel { route, effort: fit.fitted_effort, context_window: fit.context_window });
}

/// Carries out a choice of model. Returns the question to ask when the service's address is not complete.
fn choose_model(
    choice: Choice,
    onboarding: bool,
    state: &mut SharedAgentState,
    cmd_tx: &mpsc::UnboundedSender<WorkerCmd>,
    blocks: &mut Vec<LogBlock>,
) -> Option<ActiveModal> {
    let route = match choice {
        Choice::Go(route) => route,
        Choice::NeedsPlace(preset) => return place_modal(preset, onboarding),
    };
    let model = route.model.clone();
    let new_service = routes::changes_service(&state.cfg, &route);
    switch_to(route, new_service, state, cmd_tx, blocks);
    let effort = &state.cfg.reasoning_effort;
    blocks.push(LogBlock::Note {
        text: if onboarding {
            format!("Ready! Using {model} (effort: {effort}). Type a message or /help to start.")
        } else {
            format!("Switched to {model} (effort: {effort}).")
        },
        warn: false,
    });
    None
}

fn set_effort(
    effort: &str,
    state: &SharedAgentState,
    cmd_tx: &mpsc::UnboundedSender<WorkerCmd>,
    blocks: &mut Vec<LogBlock>,
) {
    let _ = cmd_tx.send(WorkerCmd::SetEffort(effort.to_string()));
    blocks.push(LogBlock::Note { text: format!("Reasoning effort: {effort}"), warn: false });
    if let Err(e) = routes::save_effort(&state.cfg, effort) {
        blocks.push(LogBlock::Note { text: format!("Not saved as the default: {e}"), warn: true });
    }
}

fn current_completions(
    comp: &Composer,
    user_cmds: &[usercommands::UserCommand],
    file_index: &mut inputs::FileIndex,
) -> Vec<(String, String)> {
    if comp.menu_closed_at.as_ref() == Some(&comp.text) {
        return Vec::new();
    }
    if comp.text.starts_with('/') && !comp.text.contains('\n') && !comp.text.contains(' ') {
        let q = comp.text.to_ascii_lowercase();
        let mut out: Vec<(String, String)> = BUILTIN_COMMANDS
            .iter()
            .filter(|(c, _)| c.starts_with(&q))
            .map(|(c, d)| ((*c).to_string(), (*d).to_string()))
            .collect();
        for uc in user_cmds {
            let full = format!("/{}", uc.name);
            if full.to_ascii_lowercase().starts_with(&q) {
                out.push((full, uc.description.clone()));
            }
        }
        return out;
    }
    if let Some((_, q)) = comp.active_at_query() {
        return file_index
            .search(&q, 12)
            .into_iter()
            .map(|rel| (format!("@{rel}"), String::new()))
            .collect();
    }
    Vec::new()
}

fn apply_completion(comp: &mut Composer, choice: &str) {
    if comp.text.starts_with('/') && choice.starts_with('/') {
        comp.text = choice.to_string();
        comp.cursor = comp.text.len();
        return;
    }
    if let Some((at_pos, _)) = comp.active_at_query() {
        comp.text.replace_range(at_pos..comp.cursor, &format!("{choice} "));
        comp.cursor = at_pos + choice.len() + 1;
    }
}

enum SlashOutcome {
    Handled,
    Quit,
    PromptUserCmd(String),
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_command(
    input: &str,
    user_cmds: &[usercommands::UserCommand],
    state: &mut SharedAgentState,
    cwd: &Path,
    last_reply: &str,
    code_snippets: &[String],
    expanded: &mut bool,
    theme_mode: &mut String,
    thinking_mode: &mut String,
    pal: &mut Palette,
    guard: &mut ScreenGuard,
    composer: &mut Composer,
    cmd_tx: &mpsc::UnboundedSender<WorkerCmd>,
    blocks: &mut Vec<LogBlock>,
    modal: &mut Option<ActiveModal>,
) -> SlashOutcome {
    let mut parts = input.splitn(2, ' ');
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.next().unwrap_or("").trim();

    match cmd.as_str() {
        "/quit" | "/exit" | "/q" => return SlashOutcome::Quit,
        "/help" => {
            let mut txt = String::from("Slash commands:\n");
            for (c, d) in BUILTIN_COMMANDS {
                txt.push_str(&format!("  {c:<14} {d}\n"));
            }
            if !user_cmds.is_empty() {
                txt.push_str("\nCustom commands:\n");
                for uc in user_cmds {
                    txt.push_str(&format!("  /{:<13} {}\n", uc.name, uc.description));
                }
            }
            txt.push('\n');
            txt.push_str(render::shortcuts_card());
            blocks.push(LogBlock::Note { text: txt, warn: false });
        }
        "/vim" => {
            composer.vim_enabled = !composer.vim_enabled;
            composer.vim_normal = false;
            blocks.push(LogBlock::Note {
                text: format!("Vi composer mode {}.", if composer.vim_enabled { "ON" } else { "OFF" }),
                warn: false,
            });
        }
        "/mouse" => {
            let on = !guard.mouse;
            guard.set_mouse(on);
            blocks.push(LogBlock::Note {
                text: format!(
                    "Mouse mode {} ({}).",
                    if on { "ON" } else { "OFF" },
                    if on { "wheel scroll & drag-copy active" } else { "native terminal text selection" }
                ),
                warn: false,
            });
        }
        "/expand" => {
            *expanded = !*expanded;
        }
        "/theme" => {
            if arg.is_empty() {
                *modal = Some(ActiveModal::Select {
                    title: "Choose color theme".into(),
                    subtitle: format!("Current: {theme_mode}"),
                    options: vec![
                        SelectOption { label: "auto".into(), hint: "light if COLORFGBG says so, otherwise dark".into(), value: "auto".into() },
                        SelectOption { label: "dark".into(), hint: "dark palette".into(), value: "dark".into() },
                        SelectOption { label: "light".into(), hint: "light palette".into(), value: "light".into() },
                    ],
                    cursor: match theme_mode.as_str() { "dark" => 1, "light" => 2, _ => 0 },
                    kind: ModalKind::Theme,
                });
            } else if !["auto", "dark", "light"].contains(&arg.to_ascii_lowercase().as_str()) {
                blocks.push(LogBlock::Error { text: "/theme takes one of: auto, dark, light".into() });
            } else {
                *theme_mode = arg.to_ascii_lowercase();
                *pal = style::palette_for(theme_mode);
                let _ = session::save_setting("theme", json!(theme_mode));
                blocks.push(LogBlock::Note { text: format!("Theme set to {theme_mode}."), warn: false });
            }
        }
        "/thinking" => {
            if arg.is_empty() {
                *modal = Some(ActiveModal::Select {
                    title: "Reasoning display".into(),
                    subtitle: format!("Current: {thinking_mode}"),
                    options: vec![
                        SelectOption { label: "titles".into(), hint: "one-line italic headings (Ctrl+O expands)".into(), value: "titles".into() },
                        SelectOption { label: "full".into(), hint: "stream full reasoning summaries".into(), value: "full".into() },
                        SelectOption { label: "off".into(), hint: "hide reasoning output".into(), value: "off".into() },
                    ],
                    cursor: match thinking_mode.as_str() { "full" => 1, "off" => 2, _ => 0 },
                    kind: ModalKind::Thinking,
                });
            } else if !["titles", "full", "off"].contains(&arg.to_ascii_lowercase().as_str()) {
                blocks.push(LogBlock::Error { text: "/thinking takes one of: titles, full, off".into() });
            } else {
                *thinking_mode = arg.to_ascii_lowercase();
                let _ = session::save_setting("thinking_display", json!(thinking_mode));
                blocks.push(LogBlock::Note { text: format!("Thinking display: {thinking_mode}"), warn: false });
            }
        }
        "/model" => {
            if arg.is_empty() {
                *modal = Some(build_model_modal(state, false));
            } else {
                *modal = choose_model(routes::typed(arg, &state.cfg), false, state, cmd_tx, blocks);
            }
        }
        "/effort" => {
            let effs = catalog::efforts_for(&state.cfg.api_base, &state.cfg.model);
            let arg = arg.to_ascii_lowercase();
            if arg.is_empty() {
                if effs.is_empty() {
                    blocks.push(LogBlock::Note {
                        text: format!("Model {} does not expose configurable effort tiers.", state.cfg.model),
                        warn: false,
                    });
                } else {
                    let cur = effs.iter().position(|e| e == &state.cfg.reasoning_effort).unwrap_or(0);
                    *modal = Some(ActiveModal::Select {
                        title: format!("Reasoning effort for {}", state.cfg.model),
                        subtitle: format!("Current: {}", state.cfg.reasoning_effort),
                        options: effs
                            .into_iter()
                            .map(|e| SelectOption { label: e.clone(), hint: String::new(), value: e })
                            .collect(),
                        cursor: cur,
                        kind: ModalKind::Effort,
                    });
                }
            } else if !effs.is_empty() && !effs.contains(&arg) {
                let text = format!("{} takes one of: {}", state.cfg.model, effs.join(", "));
                blocks.push(LogBlock::Error { text });
            } else {
                set_effort(&arg, state, cmd_tx, blocks);
            }
        }
        "/diff" => {
            let snaps = Snapshots::new(&state.dir, cwd);
            if let Some(msg) = snaps.disabled {
                blocks.push(LogBlock::Note { text: msg, warn: true });
            } else {
                let entries = snaps.entries();
                let all = arg == "all" || arg.starts_with("all ");
                let path = if all { arg[3..].trim() } else { arg };
                let within = Path::new(path).strip_prefix(cwd).map(|p| p.to_string_lossy().into_owned());
                let path = within.unwrap_or_else(|_| path.to_string());
                let target = if all {
                    entries.first()
                } else {
                    entries.last()
                };
                if let Some(e) = target {
                    // Narrowed before it is shortened, or the file asked for could be in the part left out.
                    let patch = snaps.diff(&e.commit, 10_000_000).map(|patch| {
                        let patch = if path.is_empty() { patch } else { turns::patch_for(&patch, &path) };
                        win::truncate_middle(&patch, 100_000, None)
                    });
                    match patch {
                        Ok(patch) if patch.trim().is_empty() => {
                            let place = if path.is_empty() { String::new() } else { format!(" in {path}") };
                            blocks.push(LogBlock::Note { text: format!("No file changes{place}."), warn: false });
                        }
                        Ok(patch) => blocks.push(LogBlock::Diff {
                            title: if all { "Session changes".into() } else { format!("Changes since `{}`", e.label) },
                            patch,
                        }),
                        Err(e) => blocks.push(LogBlock::Error { text: e.to_string() }),
                    }
                } else {
                    blocks.push(LogBlock::Note { text: "No snapshots recorded yet in this session.".into(), warn: false });
                }
            }
        }
        "/undo" => {
            let _ = cmd_tx.send(WorkerCmd::PlanUndo { force: arg == "--force" || arg == "force" });
        }
        "/rewind" => {
            *modal = Some(build_rewind_modal(&state.dir, cwd));
        }
        "/copy" => {
            let target: Option<String> = if arg == "code" {
                code_snippets.last().cloned()
            } else if let Ok(n) = arg.parse::<usize>() {
                if n > 0 {
                    code_snippets.get(code_snippets.len().saturating_sub(n)).cloned()
                } else {
                    None
                }
            } else if !last_reply.trim().is_empty() {
                Some(last_reply.to_string())
            } else {
                None
            };
            match target {
                Some(txt) => match clipboard::copy_text(&txt) {
                    Ok(()) => blocks.push(LogBlock::Note {
                        text: format!("Copied {} chars to Windows clipboard.", txt.len()),
                        warn: false,
                    }),
                    Err(e) => blocks.push(LogBlock::Error { text: format!("Clipboard error: {e}") }),
                },
                None => blocks.push(LogBlock::Note { text: "Nothing to copy yet.".into(), warn: false }),
            }
        }
        "/fork" | "/branch" => {
            let _ = cmd_tx.send(WorkerCmd::ForkSession);
        }
        "/new" | "/clear" => {
            let _ = cmd_tx.send(WorkerCmd::NewSession);
        }
        "/rename" => {
            if arg.is_empty() {
                blocks.push(LogBlock::Note { text: "Usage: /rename <new title>".into(), warn: false });
            } else {
                let _ = cmd_tx.send(WorkerCmd::SaveTitle(arg.to_string()));
            }
        }
        "/context" => {
            let tpath = state.dir.join("transcript.json");
            let before = fs::read(&tpath).ok();
            let (text, warn) = match guard.suspend(|| open_in_editor(&tpath)) {
                Err(e) => (e, true),
                Ok(()) if fs::read(&tpath).ok() == before => ("The context is unchanged.".to_string(), false),
                Ok(()) => {
                    let _ = cmd_tx.send(WorkerCmd::SyncEdits);
                    ("Your edits are sent with the next message (an invalid edit is reported and ignored).".into(), false)
                }
            };
            blocks.push(LogBlock::Note { text, warn });
        }
        "/export" => {
            let is_md = arg.eq_ignore_ascii_case("md") || arg.ends_with(".md");
            let info = session::info(&state.dir);
            let title = if info.title.is_empty() { &state.session_id } else { &info.title };
            let default_name = format!(
                "freehand-{}.{}",
                state.session_id,
                if is_md { "md" } else { "html" }
            );
            let dest = if !arg.is_empty() && !arg.eq_ignore_ascii_case("html") && !arg.eq_ignore_ascii_case("md") {
                cwd.join(arg)
            } else {
                cwd.join(default_name)
            };
            let body = if is_md {
                session::export_markdown(&state.dir)
            } else {
                export::export_html(&state.dir, title)
            };
            match fs::write(&dest, body) {
                Ok(()) => blocks.push(LogBlock::Note {
                    text: format!("Exported session to {}", dest.display()),
                    warn: false,
                }),
                Err(e) => blocks.push(LogBlock::Error { text: format!("Export failed: {e}") }),
            }
        }
        "/status" | "/usage" => {
            let msg = format!(
                "Session:   {}\nModel:     {} ({}, effort={})\nContext:   {} / {}\nTokens:    in {} (cached {}) · out {}\nCost:      ${:.4} ({} model call(s))",
                state.session_id,
                state.cfg.model,
                providers::format_name(&state.cfg.provider),
                state.cfg.reasoning_effort,
                meter::format_tokens(state.meta.last_context_tokens),
                state.cfg.context_window.map(meter::format_tokens).unwrap_or_else(|| "?".into()),
                state.meta.input_tokens,
                state.meta.cached_tokens,
                state.meta.output_tokens,
                state.meta.cost_usd,
                state.meta.model_calls,
            );
            blocks.push(LogBlock::Note { text: msg, warn: false });
        }
        "/skills" => {
            let trusted = session::trust(cwd) == Some(true);
            let list = session::skills(cwd, trusted);
            if list.is_empty() {
                blocks.push(LogBlock::Note { text: "No skills discovered.".into(), warn: false });
            } else {
                let mut msg = String::from("Available skills:\n");
                for s in list {
                    msg.push_str(&format!("  {:<22} {}\n", s.name, s.description));
                }
                blocks.push(LogBlock::Note { text: msg, warn: false });
            }
        }
        "/mcp" => {
            let srvs = mcp::servers(cwd);
            if srvs.is_empty() {
                blocks.push(LogBlock::Note { text: "No MCP servers configured. Use `freehand mcp add ...`.".into(), warn: false });
            } else {
                let mut msg = String::from("Configured MCP servers:\n");
                for (n, s) in srvs {
                    msg.push_str(&format!("  {n:<18} {}\n", s.describe()));
                }
                blocks.push(LogBlock::Note { text: msg, warn: false });
            }
        }
        "/resume" => {
            *modal = Some(build_resume_modal(cwd, false, &state.session_id));
        }
        "/login" => {
            *modal = Some(build_login_modal(false, None));
        }
        "/install" => {
            *modal = Some(build_install_modal());
        }
        "/logout" => {
            let store = Store::default();
            let mut opts = Vec::new();
            if store.has_login() {
                opts.push(SelectOption {
                    label: "ChatGPT OAuth login".into(),
                    hint: "remove active browser login".into(),
                    value: "chatgpt".into(),
                });
            }
            for k in store.api_keys().into_keys() {
                opts.push(SelectOption {
                    label: k.clone(),
                    hint: "saved API key".into(),
                    value: k,
                });
            }
            if opts.is_empty() {
                blocks.push(LogBlock::Note { text: "No saved logins or API keys found.".into(), warn: false });
            } else {
                *modal = Some(ActiveModal::Select {
                    title: "Remove saved credentials".into(),
                    subtitle: "".into(),
                    options: opts,
                    cursor: 0,
                    kind: ModalKind::LogoutService,
                });
            }
        }
        other => {
            let taken: Vec<&str> = BUILTIN_COMMANDS.iter().map(|(c, _)| *c).collect();
            let trusted = state.cfg.project_instructions == Some(true);
            if let Some(prompt) = usercommands::expand(cwd, input, trusted, &taken) {
                return SlashOutcome::PromptUserCmd(prompt);
            }
            let suggestion = closest_command(other, user_cmds);
            let mut msg = format!("Unknown command `{other}`.");
            if let Some(s) = suggestion {
                msg.push_str(&format!(" Did you mean `{s}`?"));
            }
            blocks.push(LogBlock::Error { text: msg });
        }
    }
    SlashOutcome::Handled
}

fn closest_command(typed: &str, user_cmds: &[usercommands::UserCommand]) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    let all = BUILTIN_COMMANDS
        .iter()
        .map(|(c, _)| (*c).to_string())
        .chain(user_cmds.iter().map(|u| format!("/{}", u.name)));
    for c in all {
        let d = levenshtein(typed, &c);
        if d <= 3 && best.as_ref().is_none_or(|(bd, _)| d < *bd) {
            best = Some((d, c));
        }
    }
    best.map(|(_, c)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=bv.len()).collect();
    let mut cur = vec![0usize; bv.len() + 1];
    for (i, &ac) in av.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &bc) in bv.iter().enumerate() {
            let cost = usize::from(ac != bc);
            cur[j + 1] = (cur[j] + 1).min(prev[j + 1] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[bv.len()]
}

fn build_install_modal() -> ActiveModal {
    ActiveModal::Select {
        title: "Install Freehand to your Windows PATH?".into(),
        subtitle: "Copy freehand.exe to %LOCALAPPDATA%\\Programs\\Freehand and add it to User PATH".into(),
        options: vec![
            SelectOption {
                label: "Yes, install & add to PATH".into(),
                hint: "recommended — launch `freehand` from any folder".into(),
                value: "install".into(),
            },
            SelectOption {
                label: "Not now, run portable".into(),
                hint: "continue in the current folder without installing".into(),
                value: "skip".into(),
            },
        ],
        cursor: 0,
        kind: ModalKind::InstallToPath,
    }
}

fn build_trust_modal(cwd: &Path) -> ActiveModal {
    ActiveModal::Select {
        title: "Trust this project folder?".into(),
        subtitle: format!(
            "Load AGENTS.md, CLAUDE.md, skills, hooks, and project MCP servers in {}",
            cwd.display()
        ),
        options: vec![
            SelectOption {
                label: "Yes, trust this project".into(),
                hint: "recommended for your own repos".into(),
                value: "yes".into(),
            },
            SelectOption {
                label: "No, keep restricted".into(),
                hint: "ignore project instructions and hooks".into(),
                value: "no".into(),
            },
        ],
        cursor: 0,
        kind: ModalKind::Trust,
    }
}

fn build_login_modal(onboarding: bool, note: Option<&str>) -> ActiveModal {
    let mut opts = vec![SelectOption {
        label: "ChatGPT OAuth (browser PKCE)".into(),
        hint: "OpenAI Responses subscription".into(),
        value: "chatgpt".into(),
    }];
    for svc in session::services() {
        let hint = if svc.api_key_env.is_empty() {
            format!("gcloud ADC ({})", svc.default_model)
        } else {
            format!("{} ({})", svc.api_key_env, svc.default_model)
        };
        opts.push(SelectOption {
            label: svc.label.to_string(),
            hint,
            value: svc.id.to_string(),
        });
    }
    ActiveModal::Select {
        title: if onboarding {
            "First-run setup: Sign in or add an API key".into()
        } else {
            "Sign in or save an API key".into()
        },
        subtitle: note
            .unwrap_or("Stored safely in ~/.freehand/auth.json (Esc to configure later)")
            .to_string(),
        options: opts,
        cursor: 0,
        kind: ModalKind::LoginService { onboarding },
    }
}

/// Asks for the part of a service's address that only the person knows.
fn place_modal(preset: &session::ServicePreset, onboarding: bool) -> Option<ActiveModal> {
    let (placeholder, hint, offered) = [
        ("{region}", "AWS region", "us-east-1"),
        ("{resource}", "Azure resource name", ""),
        ("{project}", "Google Cloud project ID", ""),
    ]
    .into_iter()
    .find(|(place, _, _)| preset.api_base.contains(place))?;
    Some(ActiveModal::PlaceInput {
        title: format!("Configure {}", preset.label),
        hint: hint.into(),
        preset_id: preset.id.to_string(),
        placeholder: placeholder.into(),
        buf: offered.into(),
        onboarding,
    })
}

fn build_initial_onboarding_modal(cwd: &Path, cfg: &AgentConfig) -> Option<ActiveModal> {
    if crate::running_from_downloads() && !crate::is_installed_on_system() {
        return Some(build_install_modal());
    }
    if session::trust(cwd).is_none() {
        return Some(build_trust_modal(cwd));
    }
    if session::credentials_problem(cfg).is_some() {
        return Some(build_login_modal(
            true,
            Some("No API key or ChatGPT login detected — pick a sign-in method to start"),
        ));
    }
    None
}

fn build_model_modal(state: &SharedAgentState, onboarding: bool) -> ActiveModal {
    let (model, effort) = (&state.cfg.model, &state.cfg.reasoning_effort);
    let mut opts = Vec::new();
    let mut seen = HashSet::new();
    for (service, name, hint) in routes::BUILTIN_MODELS {
        seen.insert(*name);
        opts.push(SelectOption { label: (*name).into(), hint: (*hint).into(), value: format!("{service}|{name}") });
    }
    for svc in session::services() {
        if seen.insert(svc.default_model) {
            opts.push(SelectOption {
                label: svc.default_model.to_string(),
                hint: svc.label.to_string(),
                value: format!("{}|{}", svc.id, svc.default_model),
            });
        }
    }
    // The model in use keeps its service: another one may offer a model of the same name.
    let current = SelectOption { label: model.clone(), hint: "in use".into(), value: format!("|{model}") };
    let cur = opts.iter().position(|o| o.label == *model);
    match cur {
        Some(i) => opts[i] = current,
        None => opts.insert(0, current),
    }
    ActiveModal::Select {
        title: if onboarding {
            "Choose your default model".into()
        } else {
            "Select model".into()
        },
        subtitle: format!("Current: {model} ({effort}) · used for this session and new ones"),
        options: opts,
        cursor: cur.unwrap_or(0),
        kind: ModalKind::Model { onboarding },
    }
}

fn build_rewind_modal(session_dir: &Path, cwd: &Path) -> ActiveModal {
    let snaps = Snapshots::new(session_dir, cwd);
    let entries = snaps.entries();
    let mut opts: Vec<SelectOption> = entries
        .iter()
        .enumerate()
        .rev()
        .map(|(idx, e)| SelectOption {
            label: format!("Turn {}: {}", idx + 1, style::clip(&e.label, 48)),
            hint: format!("restore before turn {}", idx + 1),
            value: idx.to_string(),
        })
        .collect();
    if opts.is_empty() {
        opts.push(SelectOption {
            label: "No snapshots available".into(),
            hint: "".into(),
            value: "".into(),
        });
    }
    ActiveModal::Select {
        title: "Rewind session & workspace files".into(),
        subtitle: "Enter restores files & truncates transcript · Esc cancels".into(),
        options: opts,
        cursor: 0,
        kind: ModalKind::Rewind,
    }
}

fn build_resume_modal(cwd: &Path, show_all: bool, current: &str) -> ActiveModal {
    let list = if show_all {
        session::all_sessions()
    } else {
        session::for_cwd(cwd)
    };
    let opts: Vec<SelectOption> = list
        .into_iter()
        .filter(|s| s.id != current)
        .take(30)
        .map(|s| {
            let pin = if s.pinned { "★ " } else { "" };
            let title = if s.title.is_empty() { "(untitled)" } else { &s.title };
            SelectOption {
                label: format!("{pin}{}", style::clip(title, 44)),
                hint: format!("{} · {}", s.model, s.id),
                value: s.id,
            }
        })
        .collect();
    ActiveModal::Select {
        title: if show_all { "Resume session (all projects)".into() } else { "Resume session (this folder)".into() },
        subtitle: "Ctrl+A toggle all folders · Ctrl+D delete selected · Enter resume".into(),
        options: opts,
        cursor: 0,
        kind: ModalKind::Resume { show_all },
    }
}

fn render_modal(modal: &ActiveModal, cols: usize, pal: &Palette) -> Vec<String> {
    let mut out = Vec::new();
    let w = cols.saturating_sub(6).max(20);
    out.push(format!("  {}{}{}", style::fg(pal.accent), "─".repeat(w), style::reset()));
    match modal {
        ActiveModal::Select {
            title,
            subtitle,
            options,
            cursor,
            ..
        } => {
            out.push(format!("  {}\x1b[1m{}\x1b[0m{}", style::fg(pal.text), style::clip(title, w), style::reset()));
            if !subtitle.is_empty() {
                out.push(format!("  {}{}{}", style::fg(pal.muted), style::clip(subtitle, w), style::reset()));
            }
            let max_show = 8usize.min(options.len().max(1));
            let win_start = cursor.saturating_sub(max_show / 2).min(options.len().saturating_sub(max_show));
            for (idx, opt) in options.iter().enumerate().skip(win_start).take(max_show) {
                let sel = idx == *cursor;
                let line = if opt.hint.is_empty() {
                    opt.label.clone()
                } else {
                    format!("{:<30}  {}", opt.label, opt.hint)
                };
                if sel {
                    let cs = style::clip(&line, w.saturating_sub(2));
                    let pad = " ".repeat(w.saturating_sub(style::str_width(&cs) + 2));
                    out.push(format!("  {}{}› {cs}{pad}{}", style::bg(pal.surface), style::fg(pal.accent), style::reset()));
                } else {
                    out.push(format!("    {}{}{}", style::fg(pal.muted), style::clip(&line, w.saturating_sub(2)), style::reset()));
                }
            }
        }
        ActiveModal::PlaceInput { title, hint, buf, .. } => {
            out.push(format!("  {}\x1b[1m{title}\x1b[0m{}", style::fg(pal.text), style::reset()));
            out.push(format!(
                "  {}{hint}: {}{}█  (Enter confirm · Esc cancel){}",
                style::fg(pal.accent),
                style::fg(pal.text),
                buf,
                style::reset()
            ));
        }
        ActiveModal::SecretInput { title, env_name, buf, .. } => {
            let masked = "*".repeat(buf.len().min(32));
            out.push(format!("  {}\x1b[1m{title}\x1b[0m{}", style::fg(pal.text), style::reset()));
            out.push(format!("  {}Key ({env_name}): {masked}█  (Enter save · Esc cancel){}", style::fg(pal.accent), style::reset()));
        }
        ActiveModal::ReverseHistory { query, matches, cursor } => {
            out.push(format!(
                "  {}Ctrl+R history search: {}{query}{}  ({} match(es)){}",
                style::fg(pal.accent),
                style::fg(pal.text),
                style::reset(),
                matches.len(),
                style::reset()
            ));
            let win_start = cursor.saturating_sub(2);
            for (idx, m) in matches.iter().enumerate().skip(win_start).take(5) {
                let sel = idx == *cursor;
                let one_line = m.replace('\n', " ⏎ ");
                if sel {
                    out.push(format!("  {}{}› {}{}", style::bg(pal.surface), style::fg(pal.accent), style::clip(&one_line, w - 2), style::reset()));
                } else {
                    out.push(format!("    {}{}{}", style::fg(pal.muted), style::clip(&one_line, w - 2), style::reset()));
                }
            }
        }
        ActiveModal::OAuthWaiting { url, .. } => {
            out.push(format!(
                "  {}\x1b[1mWaiting for ChatGPT browser sign-in...\x1b[0m{}",
                style::fg(pal.text),
                style::reset()
            ));
            out.push(format!(
                "  {}Complete sign-in in your browser (press C to copy link · Esc to cancel):{}",
                style::fg(pal.muted),
                style::reset()
            ));
            if !url.is_empty() {
                for line in style::wrap_plain(url, w.saturating_sub(4).max(20)) {
                    out.push(format!("  {}{}{}", style::fg(pal.accent), line, style::reset()));
                }
            }
        }
    }
    out
}

enum ModalAction {
    Keep(ActiveModal),
    Close,
    InsertComposer(String),
}

#[allow(clippy::too_many_arguments)]
async fn handle_modal_key(
    modal: ActiveModal,
    ke: KeyEvent,
    theme_mode: &mut String,
    thinking_mode: &mut String,
    pal: &mut Palette,
    state: &mut SharedAgentState,
    cwd: &Path,
    cmd_tx: &mpsc::UnboundedSender<WorkerCmd>,
    blocks: &mut Vec<LogBlock>,
    oauth_rx: &mut Option<OAuthRx>,
    oauth_task: &mut Option<tokio::task::JoinHandle<()>>,
) -> ModalAction {
    match modal {
        ActiveModal::OAuthWaiting { url, onboarding } => match ke.code {
            KeyCode::Esc => {
                if let Some(h) = oauth_task.take() {
                    h.abort();
                }
                *oauth_rx = None;
                if onboarding {
                    ModalAction::Keep(build_login_modal(
                        true,
                        Some("Cancelled browser sign-in — pick a method or press Esc"),
                    ))
                } else {
                    ModalAction::Close
                }
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                if !url.is_empty() && clipboard::copy_text(&url).is_ok() {
                    blocks.push(LogBlock::Note {
                        text: "Copied ChatGPT sign-in URL to clipboard.".into(),
                        warn: false,
                    });
                }
                ModalAction::Keep(ActiveModal::OAuthWaiting { url, onboarding })
            }
            _ => ModalAction::Keep(ActiveModal::OAuthWaiting { url, onboarding }),
        },
        ActiveModal::PlaceInput {
            title,
            hint,
            preset_id,
            placeholder,
            mut buf,
            onboarding,
        } => match ke.code {
            KeyCode::Esc => {
                if onboarding {
                    ModalAction::Keep(build_login_modal(true, None))
                } else {
                    ModalAction::Close
                }
            }
            KeyCode::Backspace => {
                buf.pop();
                ModalAction::Keep(ActiveModal::PlaceInput {
                    title,
                    hint,
                    preset_id,
                    placeholder,
                    buf,
                    onboarding,
                })
            }
            KeyCode::Enter => {
                let val = buf.trim().to_string();
                if val.is_empty() {
                    return ModalAction::Keep(ActiveModal::PlaceInput {
                        title,
                        hint,
                        preset_id,
                        placeholder,
                        buf,
                        onboarding,
                    });
                }
                if let Some(preset) = session::find_service(&preset_id) {
                    let resolved_base = preset.api_base.replace(&placeholder, &val);
                    if preset.auth_mode == "google" {
                        switch_to(Route::signed_in(preset, resolved_base), true, state, cmd_tx, blocks);
                        blocks.push(LogBlock::Note {
                            text: format!(
                                "Configured {} using Google Cloud ADC (`gcloud auth application-default login`).",
                                preset.label
                            ),
                            warn: false,
                        });
                        if onboarding {
                            return ModalAction::Keep(build_model_modal(state, true));
                        }
                        return ModalAction::Close;
                    }
                    return ModalAction::Keep(ActiveModal::SecretInput {
                        title: format!("Paste API key for {}", preset.label),
                        env_name: preset.api_key_env.to_string(),
                        preset_id: preset.id.to_string(),
                        api_base_override: Some(resolved_base),
                        buf: String::new(),
                        onboarding,
                    });
                }
                ModalAction::Close
            }
            KeyCode::Char('v') | KeyCode::Char('V') if ke.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(txt) = clipboard::read_text() {
                    buf.push_str(txt.trim());
                }
                ModalAction::Keep(ActiveModal::PlaceInput {
                    title,
                    hint,
                    preset_id,
                    placeholder,
                    buf,
                    onboarding,
                })
            }
            KeyCode::Char(c) if !ke.modifiers.contains(KeyModifiers::CONTROL) => {
                buf.push(c);
                ModalAction::Keep(ActiveModal::PlaceInput {
                    title,
                    hint,
                    preset_id,
                    placeholder,
                    buf,
                    onboarding,
                })
            }
            _ => ModalAction::Keep(ActiveModal::PlaceInput {
                title,
                hint,
                preset_id,
                placeholder,
                buf,
                onboarding,
            }),
        },
        ActiveModal::SecretInput {
            title,
            env_name,
            preset_id,
            api_base_override,
            mut buf,
            onboarding,
        } => match ke.code {
            KeyCode::Esc => {
                if onboarding {
                    ModalAction::Keep(build_login_modal(true, None))
                } else {
                    ModalAction::Close
                }
            }
            KeyCode::Backspace => {
                buf.pop();
                ModalAction::Keep(ActiveModal::SecretInput {
                    title,
                    env_name,
                    preset_id,
                    api_base_override,
                    buf,
                    onboarding,
                })
            }
            KeyCode::Enter => {
                let val = buf.trim().to_string();
                if !val.is_empty() {
                    let store = Store::default();
                    if store.set_api_key(&env_name, Some(&val)).is_ok() {
                        blocks.push(LogBlock::Note {
                            text: format!("Saved {env_name} in {}.", store.path.display()),
                            warn: false,
                        });
                        if let Some(preset) = session::find_service(&preset_id) {
                            let base = api_base_override.unwrap_or_else(|| preset.api_base.to_string());
                            switch_to(Route::signed_in(preset, base), true, state, cmd_tx, blocks);
                            if onboarding {
                                return ModalAction::Keep(build_model_modal(state, true));
                            }
                        } else if onboarding {
                            return ModalAction::Keep(build_model_modal(state, true));
                        }
                    }
                }
                ModalAction::Close
            }
            KeyCode::Char('v') | KeyCode::Char('V') if ke.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(txt) = clipboard::read_text() {
                    buf.push_str(txt.trim());
                }
                ModalAction::Keep(ActiveModal::SecretInput {
                    title,
                    env_name,
                    preset_id,
                    api_base_override,
                    buf,
                    onboarding,
                })
            }
            KeyCode::Char(c) if !ke.modifiers.contains(KeyModifiers::CONTROL) => {
                buf.push(c);
                ModalAction::Keep(ActiveModal::SecretInput {
                    title,
                    env_name,
                    preset_id,
                    api_base_override,
                    buf,
                    onboarding,
                })
            }
            _ => ModalAction::Keep(ActiveModal::SecretInput {
                title,
                env_name,
                preset_id,
                api_base_override,
                buf,
                onboarding,
            }),
        },
        ActiveModal::ReverseHistory {
            mut query,
            mut matches,
            mut cursor,
        } => match ke.code {
            KeyCode::Esc => ModalAction::Close,
            KeyCode::Up => {
                cursor = cursor.saturating_sub(1);
                ModalAction::Keep(ActiveModal::ReverseHistory { query, matches, cursor })
            }
            KeyCode::Down if !matches.is_empty() => {
                cursor = (cursor + 1).min(matches.len() - 1);
                ModalAction::Keep(ActiveModal::ReverseHistory { query, matches, cursor })
            }
            KeyCode::Enter => {
                if let Some(pick) = matches.get(cursor).cloned() {
                    ModalAction::InsertComposer(pick)
                } else {
                    ModalAction::Close
                }
            }
            KeyCode::Backspace | KeyCode::Char(_) => {
                if matches!(ke.code, KeyCode::Backspace) {
                    query.pop();
                } else if let KeyCode::Char(c) = ke.code {
                    if !ke.modifiers.contains(KeyModifiers::CONTROL) {
                        query.push(c);
                    }
                }
                let qlow = query.to_ascii_lowercase();
                let all = inputs::ProjectHistory::load(cwd).ordered();
                matches = all
                    .into_iter()
                    .filter(|e| qlow.is_empty() || e.text.to_ascii_lowercase().contains(&qlow))
                    .map(|e| e.text)
                    .collect();
                cursor = 0;
                ModalAction::Keep(ActiveModal::ReverseHistory { query, matches, cursor })
            }
            _ => ModalAction::Keep(ActiveModal::ReverseHistory { query, matches, cursor }),
        },
        ActiveModal::Select {
            title,
            subtitle,
            options,
            mut cursor,
            kind,
        } => {
            if ke.modifiers.contains(KeyModifiers::CONTROL) {
                if let ModalKind::Resume { show_all } = kind {
                    if matches!(ke.code, KeyCode::Char('a') | KeyCode::Char('A')) {
                        return ModalAction::Keep(build_resume_modal(cwd, !show_all, &state.session_id));
                    }
                    if matches!(ke.code, KeyCode::Char('d') | KeyCode::Char('D')) {
                        if let Some(opt) = options.get(cursor) {
                            return ModalAction::Keep(ActiveModal::Select {
                                title: format!("Delete “{}”?", opt.label.trim_end()),
                                subtitle: opt.value.clone(),
                                options: vec![
                                    SelectOption { label: "No, keep it".into(), hint: "".into(), value: "no".into() },
                                    SelectOption {
                                        label: "Yes, delete it".into(),
                                        hint: format!("moved to {}", win::home_dir().join("trash").display()),
                                        value: "yes".into(),
                                    },
                                ],
                                cursor: 0,
                                kind: ModalKind::ConfirmTrash { id: opt.value.clone(), show_all },
                            });
                        }
                    }
                }
            }
            match ke.code {
                KeyCode::Esc => match kind {
                    ModalKind::InstallToPath => {
                        if session::trust(cwd).is_none() {
                            ModalAction::Keep(build_trust_modal(cwd))
                        } else if session::credentials_problem(&state.cfg).is_some() {
                            ModalAction::Keep(build_login_modal(true, None))
                        } else {
                            ModalAction::Close
                        }
                    }
                    ModalKind::Trust => {
                        // Backing out is not an answer: nothing is saved, and the question comes back next time.
                        blocks.push(LogBlock::Note {
                            text: "Not trusted for now: this folder's instructions and skills are left out. \
                                   You will be asked again next time."
                                .into(),
                            warn: true,
                        });
                        if session::credentials_problem(&state.cfg).is_some() {
                            ModalAction::Keep(build_login_modal(true, None))
                        } else {
                            ModalAction::Close
                        }
                    }
                    ModalKind::ConfirmTrash { show_all, .. } => {
                        ModalAction::Keep(build_resume_modal(cwd, show_all, &state.session_id))
                    }
                    _ => ModalAction::Close,
                },
                KeyCode::Up => {
                    cursor = cursor.saturating_sub(1);
                    ModalAction::Keep(ActiveModal::Select { title, subtitle, options, cursor, kind })
                }
                KeyCode::Down if !options.is_empty() => {
                    cursor = (cursor + 1).min(options.len() - 1);
                    ModalAction::Keep(ActiveModal::Select { title, subtitle, options, cursor, kind })
                }
                KeyCode::Enter => {
                    let Some(chosen) = options.get(cursor).cloned() else {
                        return ModalAction::Close;
                    };
                    match kind {
                        ModalKind::InstallToPath => {
                            if chosen.value == "install" {
                                match crate::install_self_to_path() {
                                    Ok(exe) => {
                                        blocks.push(LogBlock::Note {
                                            text: format!(
                                                "Installed {} (added to User PATH). Run `freehand` from any new terminal!",
                                                exe.display()
                                            ),
                                            warn: false,
                                        });
                                    }
                                    Err(e) => {
                                        blocks.push(LogBlock::Error {
                                            text: format!("Install failed: {e} (continuing portable)"),
                                        });
                                    }
                                }
                            } else {
                                blocks.push(LogBlock::Note {
                                    text: "Continuing in portable mode (run /install or `freehand install` anytime)."
                                        .into(),
                                    warn: false,
                                });
                            }
                            if session::trust(cwd).is_none() {
                                return ModalAction::Keep(build_trust_modal(cwd));
                            }
                            if session::credentials_problem(&state.cfg).is_some() {
                                return ModalAction::Keep(build_login_modal(true, None));
                            }
                        }
                        ModalKind::Trust => {
                            let _ = cmd_tx.send(WorkerCmd::SetTrust(chosen.value == "yes"));
                            if session::credentials_problem(&state.cfg).is_some() {
                                return ModalAction::Keep(build_login_modal(true, None));
                            }
                        }
                        ModalKind::Theme => {
                            *theme_mode = chosen.value;
                            *pal = style::palette_for(theme_mode);
                            let _ = session::save_setting("theme", json!(theme_mode));
                        }
                        ModalKind::Thinking => {
                            *thinking_mode = chosen.value;
                            let _ = session::save_setting("thinking_display", json!(thinking_mode));
                        }
                        ModalKind::Effort => {
                            set_effort(&chosen.value, state, cmd_tx, blocks);
                        }
                        ModalKind::Model { onboarding } => {
                            let choice = routes::picked(&chosen.value, &state.cfg);
                            if let Some(question) = choose_model(choice, onboarding, state, cmd_tx, blocks) {
                                return ModalAction::Keep(question);
                            }
                        }
                        ModalKind::LoginService { onboarding } => {
                            if chosen.value == "chatgpt" {
                                if let Some(prev) = oauth_task.take() {
                                    prev.abort();
                                }
                                *oauth_rx = None;

                                let store = Store::default();
                                let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
                                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                                let url_slot = std::sync::Mutex::new(Some(url_tx));
                                let handle = tokio::spawn(async move {
                                    let res = store
                                        .login_chatgpt(false, |u| {
                                            if let Some(tx) = url_slot.lock().unwrap().take() {
                                                let _ = tx.send(u.to_string());
                                            }
                                        })
                                        .await;
                                    let _ = done_tx.send((onboarding, res));
                                });

                                let auth_url = tokio::time::timeout(Duration::from_millis(600), url_rx)
                                    .await
                                    .ok()
                                    .and_then(Result::ok)
                                    .unwrap_or_default();
                                if !auth_url.is_empty() {
                                    if let Err(e) = win::open_url(&auth_url) {
                                        blocks.push(LogBlock::Note {
                                            text: format!(
                                                "Could not auto-launch browser ({e}); open the URL below manually."
                                            ),
                                            warn: true,
                                        });
                                    }
                                }
                                *oauth_task = Some(handle);
                                *oauth_rx = Some(done_rx);
                                return ModalAction::Keep(ActiveModal::OAuthWaiting {
                                    url: auth_url,
                                    onboarding,
                                });
                            } else if let Some(preset) = session::find_service(&chosen.value) {
                                if let Some(question) = place_modal(preset, onboarding) {
                                    return ModalAction::Keep(question);
                                }
                                return ModalAction::Keep(ActiveModal::SecretInput {
                                    title: format!("Paste API key for {}", preset.label),
                                    env_name: preset.api_key_env.to_string(),
                                    preset_id: preset.id.to_string(),
                                    api_base_override: None,
                                    buf: String::new(),
                                    onboarding,
                                });
                            }
                        }
                        ModalKind::LogoutService => {
                            let store = Store::default();
                            if chosen.value == "chatgpt" {
                                let _ = store.logout_chatgpt().await;
                                blocks.push(LogBlock::Note { text: "Signed out of ChatGPT.".into(), warn: false });
                            } else {
                                let _ = store.set_api_key(&chosen.value, None);
                                blocks.push(LogBlock::Note { text: format!("Removed key {}.", chosen.value), warn: false });
                            }
                        }
                        ModalKind::Rewind => {
                            if let Ok(idx) = chosen.value.parse::<usize>() {
                                let _ = cmd_tx.send(WorkerCmd::RewindTo { turn_index: idx, force: false });
                            }
                        }
                        ModalKind::ConfirmUndo { force } => {
                            if chosen.value == "yes" {
                                let _ = cmd_tx.send(WorkerCmd::Undo { force });
                            } else {
                                blocks.push(LogBlock::Note { text: "Kept.".into(), warn: false });
                            }
                        }
                        ModalKind::ConfirmTrash { id, show_all } => {
                            if chosen.value == "yes" {
                                let dir = session::resolve_session(&id).ok_or_else(|| "it is gone".to_string());
                                blocks.push(match dir.and_then(|d| session::trash(&d).map_err(|e| e.to_string())) {
                                    Ok(_) => LogBlock::Note { text: format!("Moved session {id} to trash."), warn: false },
                                    Err(e) => LogBlock::Error { text: format!("Not deleted: {e}") },
                                });
                            }
                            return ModalAction::Keep(build_resume_modal(cwd, show_all, &state.session_id));
                        }
                        ModalKind::ConflictUndo => {
                            if chosen.value == "force" {
                                let _ = cmd_tx.send(WorkerCmd::Undo { force: true });
                            }
                        }
                        ModalKind::ConflictRewind { turn_index } => {
                            if chosen.value == "force" {
                                let _ = cmd_tx.send(WorkerCmd::RewindTo { turn_index, force: true });
                            }
                        }
                        ModalKind::Resume { .. } => {
                            if let Some(target_dir) = session::resolve_session(&chosen.value) {
                                let _ = cmd_tx.send(WorkerCmd::OpenSession(target_dir));
                            }
                        }
                    }
                    ModalAction::Close
                }
                _ => ModalAction::Keep(ActiveModal::Select { title, subtitle, options, cursor, kind }),
            }
        }
    }
}

fn strip_log_gutter(line: &str) -> String {
    let mut s = line;
    if let Some(rest) = s.strip_prefix("  ") {
        s = rest;
    } else if let Some(rest) = s.strip_prefix(' ') {
        s = rest;
    }
    for prefix in ["├─ ", "╰─ ", "│  ", "│ ", "› "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
            break;
        }
    }
    s.trim_end().to_string()
}

/// Soft-wraps composer paragraphs at display column `body_w`, tracking the cursor's
/// visual `(row, col)` so long prompts wrap onto subsequent visible lines smoothly.
fn wrap_composer_lines(text: &str, cursor: usize, body_w: usize) -> (Vec<String>, usize, usize) {
    let w = body_w.max(8);
    if text.is_empty() {
        return (vec![String::new()], 0, 0);
    }
    let safe_cursor = cursor.min(text.len());
    let mut out: Vec<String> = Vec::new();
    let mut cur_line = String::new();
    let mut cur_w = 0usize;
    let mut c_row = 0usize;
    let mut c_col = 0usize;
    let mut found_cursor = false;

    for (idx, ch) in text.char_indices() {
        if idx == safe_cursor && !found_cursor {
            c_row = out.len();
            c_col = cur_w;
            found_cursor = true;
        }
        if ch == '\n' {
            out.push(std::mem::take(&mut cur_line));
            cur_w = 0;
            continue;
        }
        // A combining mark has no width of its own and must stay with its base; a control character takes one column.
        let cw = if ch.is_control() { 1 } else { style::char_width(ch) };
        if cw > 0 && cur_w + cw > w && !cur_line.is_empty() {
            out.push(std::mem::take(&mut cur_line));
            cur_w = 0;
            if found_cursor && c_row == out.len() - 1 && idx == safe_cursor {
                c_row = out.len();
                c_col = 0;
            }
        }
        cur_line.push(ch);
        cur_w += cw;
    }
    if !found_cursor {
        c_row = out.len();
        c_col = cur_w;
    }
    out.push(cur_line);
    if c_col >= w && w > 0 {
        c_col = w.saturating_sub(1);
    }
    (out, c_row, c_col)
}

#[allow(clippy::too_many_arguments)]
fn format_footer(
    cols: usize,
    state: &SharedAgentState,
    composer: &Composer,
    busy: bool,
    slam_active: bool,
    flash_msg: Option<&str>,
    search_status: Option<&str>,
    bar_style: &str,
    pal: &Palette,
) -> String {
    let is_shell = composer.text.trim_start().starts_with('!');
    let (hint_text, hint_color) = if let Some(srch) = search_status {
        (format!("{srch} · Enter older · Down newer · Esc close"), pal.accent)
    } else if let Some(msg) = flash_msg {
        (msg.to_string(), pal.good)
    } else if composer.vim_enabled && composer.vim_normal {
        ("-- NORMAL -- · i or a to type".into(), pal.accent)
    } else if is_shell {
        ("! shell · Enter runs command · !! private".into(), pal.warn)
    } else if busy {
        ("enter queues a message".into(), pal.dim)
    } else {
        ("? for shortcuts".into(), pal.dim)
    };

    let ctx_bar = if slam_active {
        "            ".to_string()
    } else {
        meter::context_bar(
            state.meta.last_context_tokens,
            state.cfg.context_window,
            12,
            bar_style,
            pal,
        )
    };
    let cost_part = if state.meta.cost_known && state.meta.cost_usd >= 0.0001 {
        format!("   ${:.4}", state.meta.cost_usd)
    } else {
        String::new()
    };

    // Match upstream tui.py `_footer`: `<model>   <hint>` on left, `context <bar>   $cost` flush right
    let left_full = format!(
        "  {}{}{}   {}{hint_text}{}",
        style::fg(pal.muted),
        state.cfg.model,
        style::reset(),
        style::fg(hint_color),
        style::reset()
    );
    let right_full = format!(
        "{}context {}{ctx_bar}{}{cost_part}{}  ",
        style::fg(pal.dim),
        style::reset(),
        style::fg(pal.dim),
        style::reset()
    );
    let lw = style::str_width(&left_full);
    let rw = style::str_width(&right_full);
    if lw + rw + 2 <= cols {
        return format!("{left_full}{}{right_full}", " ".repeat(cols - lw - rw));
    }
    let left_model = format!("  {}{}{}", style::fg(pal.muted), state.cfg.model, style::reset());
    let lmw = style::str_width(&left_model);
    if lmw + rw + 2 <= cols {
        return format!("{left_model}{}{right_full}", " ".repeat(cols - lmw - rw));
    }
    style::clip_ansi(&left_full, cols)
}

/// Splits an editor setting into the program and its arguments. Quotes hold an argument together, and an unquoted
/// path with spaces is taken whole when it names a file.
fn editor_words(setting: &str, is_file: impl Fn(&str) -> bool) -> Vec<String> {
    let setting = setting.trim();
    let mut ends: Vec<usize> = setting.match_indices(' ').map(|(i, _)| i).collect();
    ends.push(setting.len());
    let program = ends.into_iter().rev().map(|end| &setting[..end]).find(|head| is_file(head)).unwrap_or("");
    let mut words: Vec<String> = Vec::new();
    if !program.is_empty() {
        words.push(program.to_string());
    }
    let (mut quote, mut in_word) = (None, false);
    for c in setting[program.len()..].chars() {
        if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && c.is_whitespace() {
            in_word = false;
        } else {
            if !in_word {
                words.push(String::new());
                in_word = true;
            }
            if quote.is_none() && (c == '"' || c == '\'') {
                quote = Some(c);
            } else if let Some(word) = words.last_mut() {
                word.push(c);
            }
        }
    }
    words
}

/// The file behind a program name. Windows finds only `.exe` files by a bare name, and some editors, VS Code among
/// them, put a `.cmd` on PATH.
fn find_program(name: &str) -> PathBuf {
    if Path::new(name).extension().is_some() {
        return name.into();
    }
    let found = ["exe", "cmd", "bat", "com"].iter().find_map(|ext| {
        let full = format!("{name}.{ext}");
        if name.contains(['\\', '/']) {
            Some(PathBuf::from(full)).filter(|p| p.is_file())
        } else {
            win::which_in_path(&full)
        }
    });
    found.unwrap_or_else(|| name.into())
}

fn open_in_editor(path: &Path) -> Result<(), String> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let setting = set("VISUAL").or_else(|| set("EDITOR")).unwrap_or_else(|| "notepad.exe".into());
    let words = editor_words(&setting, |p| Path::new(p).is_file() || Path::new(&format!("{p}.exe")).is_file());
    let Some((program, args)) = words.split_first() else {
        return Err(format!("The editor setting {setting:?} names no program."));
    };
    Command::new(find_program(program))
        .args(args)
        .arg(path)
        .status()
        .map(drop)
        .map_err(|e| format!("Could not start the editor {program}: {e}"))
}

/// Gives this process's tests a home folder of their own. Held while a test reads or writes settings.
#[cfg(test)]
pub(crate) fn test_home() -> std::sync::MutexGuard<'static, tempfile::TempDir> {
    static HOME: std::sync::OnceLock<Mutex<tempfile::TempDir>> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("FREEHAND_HOME", dir.path());
        Mutex::new(dir)
    });
    home.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_handles_multiline_cursor_and_atomic_tokens() {
        let mut c = Composer::new();
        c.insert_str("line one\nline two");
        assert!(c.move_line_up());
        assert_eq!(&c.text[..c.cursor], "line one");
        assert!(!c.move_line_up());
        assert!(c.move_line_down());
        assert_eq!(c.cursor, c.text.len());
        assert!(!c.move_line_down());

        // Atomic paste token (>4 lines) and atomic backspace
        c.insert_paste("a\nb\nc\nd\ne");
        assert!(c.text.contains("[Pasted text #1 +5 lines]"));
        c.backspace();
        assert_eq!(c.text, "line one\nline two");
    }

    #[test]
    fn composer_image_token_and_completion_helpers_work() {
        let mut c = Composer::new();
        c.insert_str("check ");
        c.attach_image("shot.png".into(), vec![1, 2, 3]);
        c.insert_str("@src/ma");
        let (pos, q) = c.active_at_query().unwrap();
        assert_eq!(q, "src/ma");
        assert!(pos > 0);
        apply_completion(&mut c, "@src/main.rs");
        let (expanded, imgs) = c.clear_and_take();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].0, "shot.png");
        assert!(expanded.contains("@src/main.rs"));
        assert!(!expanded.contains("[Image #1]"));

        assert_eq!(closest_command("/modl", &[]), Some("/model".into()));
    }

    #[test]
    fn onboarding_prompts_login_when_trusted_without_credentials() {
        let _home = test_home();
        let dir = tempfile::tempdir().unwrap();
        let cfg = AgentConfig {
            auth: "bearer".into(),
            api_key_env: Some("NONEXISTENT_TEST_ENV_KEY_FREEHAND".into()),
            ..Default::default()
        };
        // Simulate an already-trusted directory and verify login modal opens
        let _ = session::set_trust(dir.path(), true);
        let modal = build_initial_onboarding_modal(dir.path(), &cfg);
        assert!(matches!(
            modal,
            Some(ActiveModal::Select {
                kind: ModalKind::LoginService { onboarding: true },
                ..
            })
        ));
    }

    #[test]
    fn composer_soft_wraps_long_lines_and_tracks_cursor() {
        let (lines, row, col) = wrap_composer_lines("hello world this wraps cleanly", 30, 12);
        assert!(lines.len() >= 3, "expected soft-wrap into >= 3 rows: {lines:?}");
        assert_eq!(row, lines.len() - 1);
        assert!(col <= 12);
        assert!(lines.iter().all(|l| style::str_width(l) <= 12));
    }

    #[test]
    fn editor_settings_with_spaces_and_arguments_are_split() {
        let vscode = r"C:\Program Files\VS Code\bin\code.cmd";
        let exists = |p: &str| p == vscode;
        let words = |s: &str| editor_words(s, exists);
        assert_eq!(words(vscode), [vscode]);
        assert_eq!(words(&format!("{vscode} --wait -n")), [vscode, "--wait", "-n"]);
        assert_eq!(words(&format!("\"{vscode}\" --wait")), [vscode, "--wait"]);
        assert_eq!(words("code --wait"), ["code", "--wait"]);
        assert_eq!(words(r#"vim -c "set tw=80" '' "#), ["vim", "-c", "set tw=80", ""]);
        assert!(words("  ").is_empty());
        assert!(find_program("cmd").ends_with("cmd.exe"));
    }

    #[test]
    fn a_shell_block_that_changes_is_drawn_once_wherever_it_is() {
        let run = |id, lines: &[&str]| LogBlock::ShellRun {
            id,
            command: "dir".into(),
            shared: true,
            lines: lines.iter().map(|l| l.to_string()).collect(),
            exit_code: None,
        };
        let note = |t: &str| LogBlock::Note { text: t.into(), warn: false };
        let (line_tx, line_rx) = mpsc::unbounded_channel();
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let mut job = ShellJob {
            id: 7,
            command: "dir".into(),
            shared: true,
            lines: Vec::new(),
            line_rx,
            exit_rx,
            cancel: Arc::default(),
        };
        let mut blocks = vec![note("before"), run(7, &[]), note("after")];
        let mut log = LogCache { key: (80, false, "titles".into(), true), ..Default::default() };
        log.update(&blocks, &style::DARK);

        line_tx.send("one".into()).unwrap();
        assert_eq!(job.poll(&mut blocks), (None, Some(1)));
        log.invalidate(1);
        log.update(&blocks, &style::DARK);
        line_tx.send("two".into()).unwrap();
        exit_tx.send(0).unwrap();
        assert_eq!(job.poll(&mut blocks), (Some(0), Some(1)));
        log.invalidate(1);
        log.update(&blocks, &style::DARK);

        let mut whole = LogCache { key: log.key.clone(), ..Default::default() };
        whole.update(&blocks, &style::DARK);
        assert_eq!(log.lines, whole.lines);
        for text in ["before", "one", "two", "after"] {
            assert_eq!(log.lines.iter().filter(|l| l.contains(text)).count(), 1, "{text}");
        }
        assert_eq!((job.lines.join("\n").as_str(), job.shared), ("one\ntwo", true));
    }

    #[test]
    fn queued_messages_can_be_taken_back_until_they_are_read() {
        let wiring = Wiring::default();
        let (mut busy, mut queued, mut blocks) = (true, Vec::new(), Vec::new());
        let (tx, _rx) = mpsc::unbounded_channel();
        let image = vec![("a.png".to_string(), vec![1])];
        for (sent, typed, images) in [("one", "one", vec![]), ("long prompt", "/review", vec![]), ("", "", image)] {
            submit_user_message(
                sent.into(), typed.into(), images, &mut busy, &mut Instant::now(), &mut String::new(), &mut blocks,
                &wiring, &mut queued, &tx,
            );
        }
        assert!(blocks.is_empty());
        assert_eq!(take_back(&wiring, &mut queued).unwrap().1.len(), 1);
        assert_eq!(take_back(&wiring, &mut queued).unwrap().0, "/review");
        wiring.steer_tx.lock().unwrap().clear(); // "one" is on the wire now
        assert!(take_back(&wiring, &mut queued).is_none());
        assert_eq!(take_inbox(&wiring).len(), 1);
        assert!(take_inbox(&wiring).is_empty());
    }

    #[test]
    fn a_rewind_cuts_the_screen_at_the_messages_it_removed() {
        let user = |t: &str| LogBlock::User { text: t.into(), images: 0 };
        let note = LogBlock::Note { text: "fix it".into(), warn: false };
        let blocks = vec![user("fix it"), note.clone(), user("queued"), user("fix it\nplease"), note, user("last")];
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(screen_cut(&blocks, &names(&["last"])), 5);
        assert_eq!(screen_cut(&blocks, &names(&["fix it", "last"])), 3);
        assert_eq!(screen_cut(&blocks, &names(&["fix it", "fix it", "last"])), 0);
        assert_eq!(screen_cut(&blocks, &names(&["not shown"])), 6);
    }

    #[test]
    fn the_completion_menu_stays_closed_until_the_text_changes() {
        let mut index = inputs::FileIndex::new(PathBuf::from("."));
        let mut c = Composer::new();
        c.insert_str("/mo");
        assert!(!current_completions(&c, &[], &mut index).is_empty());
        c.menu_closed_at = Some(c.text.clone());
        assert!(current_completions(&c, &[], &mut index).is_empty());
        c.insert_str("d");
        assert_eq!(current_completions(&c, &[], &mut index)[0].0, "/model");
    }

    #[test]
    fn delete_takes_a_character_or_a_whole_token() {
        let mut c = Composer::new();
        c.insert_str("é");
        c.insert_paste("a\nb\nc\nd");
        c.insert_str("z");
        c.cursor = 0;
        c.delete_forward();
        assert!(c.text.starts_with("[Pasted text"));
        c.delete_forward();
        assert_eq!(c.text, "z");
        c.delete_forward();
        c.delete_forward();
        assert_eq!(c.text, "");
        c.insert_str("later");
        c.put_back("sooner", vec![("a.png".into(), vec![1])]);
        assert!(c.text.starts_with("sooner\n\nlater[Image #1]"));
    }

    #[test]
    fn a_combining_mark_at_the_edge_stays_with_its_base() {
        // Eight columns: seven letters, then "e" plus a combining acute accent, which adds no width.
        let text = "abcdefge\u{0301}";
        let (lines, _, _) = wrap_composer_lines(text, text.len(), 8);
        assert_eq!(lines, vec![text.to_string()]);
        // A ninth column wraps before the base letter, never between it and its mark.
        let text = "abcdefghe\u{0301}";
        let (lines, _, _) = wrap_composer_lines(text, text.len(), 8);
        assert_eq!(lines, vec!["abcdefgh".to_string(), "e\u{0301}".to_string()]);
    }
}
