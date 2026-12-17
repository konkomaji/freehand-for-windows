//! The person's workbench in the web page: interface state (SQLite `workbench.sqlite3`), terminals, files, Git, skills,
//! project scripts and the trash. Nothing here is a tool of the model. Follows upstream's `workbench.py` and
//! `workbench_state.py`; an action left out answers "Not found." or says what to use instead.

use std::collections::HashMap;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Map, Value};

use freehand_core::auth::now_epoch;
use freehand_core::win;
use freehand_session::session;

use crate::conpty::ConPtyTerminal;
use crate::gitflow;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct WorkbenchError {
    pub message: String,
    pub code: String,
    pub status: u16,
}

impl WorkbenchError {
    pub fn new(msg: impl Into<String>, status: u16) -> Self {
        Self {
            message: msg.into(),
            code: "workbench".into(),
            status,
        }
    }

    pub fn bad(msg: impl Into<String>) -> Self {
        Self::new(msg, 400)
    }
}

type Res<T> = Result<T, WorkbenchError>;

pub fn require(ok: bool, said: &str) -> Res<()> {
    if ok {
        Ok(())
    } else {
        Err(WorkbenchError::bad(said))
    }
}

fn io_err(e: std::io::Error) -> WorkbenchError {
    WorkbenchError::new(e.to_string(), 409)
}

/// A path with links followed and the case the disk has, as two spellings of one folder must compare equal. A path
/// that does not exist is returned as it is.
pub fn real(path: &Path) -> PathBuf {
    PathBuf::from(session::project_key(path))
}

/// A path as the page gets it: its scripts split and join paths at `/`.
pub fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The path `raw` names under `root`, refused when it leads out of it, through a link too. With `exists` off the last
/// parts may be missing (a deleted file in a diff).
pub fn inside(root: &Path, raw: &str, exists: bool) -> Res<PathBuf> {
    require(!raw.chars().any(char::is_control), "Invalid path.")?;
    let outside = || WorkbenchError::new("That path is outside this working folder.", 403);
    let root = real(root);
    let path = root.join(raw);
    if path.exists() {
        let path = real(&path);
        return if path.starts_with(&root) { Ok(path) } else { Err(outside()) };
    }
    let plain = Path::new(raw).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    let parent = path.ancestors().find(|p| p.exists()).map(real).unwrap_or_default();
    if !plain || !parent.starts_with(&root) {
        Err(outside())
    } else if exists {
        Err(WorkbenchError::new("That path no longer exists.", 404))
    } else {
        Ok(path)
    }
}

/// Bytes and files under a folder, links not followed. Stops at 200,000 files, and says so.
fn inventory(root: &Path) -> (u64, u64, bool) {
    let (mut bytes, mut count, mut left) = (0, 0, vec![root.to_path_buf()]);
    while let Some(dir) = left.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                left.push(entry.path());
            } else if meta.is_file() {
                bytes += meta.len();
                count += 1;
                if count >= 200_000 {
                    return (bytes, count, true);
                }
            }
        }
    }
    (bytes, count, false)
}

fn disk_free(path: &Path) -> u64 {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    free
}

/// The folders directly in `root` that hold a session, with what is known of each.
fn sessions_in(root: &Path) -> Vec<session::SessionInfo> {
    let dirs = fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path());
    dirs.filter(|p| p.join("session.json").is_file()).map(|p| session::info(&p)).collect()
}

fn same_folder(cwd: Option<&str>, path: &Path) -> bool {
    cwd.is_some_and(|c| real(Path::new(c)) == *path)
}

/// The folder of one trashed session. The id comes from the page, so anything but the plain name of a direct child
/// holding a session is refused: an empty id would name the whole trash, and `..` the user's Freehand folder.
fn trash_entry(home: &Path, data: &Value) -> Result<(String, PathBuf), WorkbenchError> {
    let id = data.get("id").and_then(Value::as_str).unwrap_or("");
    // Windows drops trailing dots, so `x.` would open `x`.
    let plain = id.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) && !id.ends_with('.');
    if id.is_empty() || !plain {
        return Err(WorkbenchError::bad("Invalid trash entry."));
    }
    let path = home.join("trash").join(id);
    let linked = fs::symlink_metadata(&path).map_or(true, |m| m.file_type().is_symlink());
    if linked || !path.join("session.json").is_file() {
        return Err(WorkbenchError::bad("Not a session."));
    }
    Ok((id.to_string(), path))
}

fn restore(home: &Path, data: &Value) -> Result<Value, WorkbenchError> {
    let (id, source) = trash_entry(home, data)?;
    let target = home.join("sessions").join(&id);
    if target.exists() {
        return Err(WorkbenchError::new("A session already has this name; nothing was overwritten.", 409));
    }
    fs::rename(&source, &target).map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
    let _ = fs::remove_file(target.join(".state").join("trashed_at"));
    Ok(json!({ "id": id }))
}

fn purge(home: &Path, data: &Value) -> Result<Value, WorkbenchError> {
    let (id, path) = trash_entry(home, data)?;
    if data.get("confirm").and_then(Value::as_str) != Some(id.as_str()) {
        return Err(WorkbenchError::bad("Type the session ID to permanently delete it."));
    }
    fs::remove_dir_all(&path).map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
    Ok(json!({ "ok": true }))
}

const STATE_KEYS: [&str; 8] = ["folded", "next", "theme", "sidebar", "drawer", "codeWrap", "wide", "noside"];
const STATE_VALUE_MAX: usize = 48_000_000;
const STATE_MAX: i64 = 96_000_000;

/// The page's own storage (drafts, panel sizes, what was seen), so it does not depend on the port. Values are strings.
pub struct StateStore {
    db_path: PathBuf,
}

impl Default for StateStore {
    fn default() -> Self {
        Self {
            db_path: win::home_dir().join("workbench.sqlite3"),
        }
    }
}

impl From<rusqlite::Error> for WorkbenchError {
    fn from(e: rusqlite::Error) -> Self {
        Self::new(format!("Interface state could not be saved or read: {e}"), 409)
    }
}

impl StateStore {
    fn open(&self) -> Res<Connection> {
        if let Some(p) = self.db_path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ui (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS revisions (key TEXT, client TEXT, seq INTEGER, PRIMARY KEY (key, client));",
        )?;
        Ok(conn)
    }

    pub fn read(&self) -> Res<Map<String, Value>> {
        let conn = self.open()?;
        let mut stmt = conn.prepare("SELECT key, value FROM ui")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.map(|r| r.map(|(k, v)| (k, json!(v)))).collect::<Result<_, _>>()?)
    }

    /// Saves what changed. An object is merged into the saved one entry by entry, null taking one out, so two tabs
    /// can save different drafts. `client` and `seq` order one tab's saves: one that arrives late changes nothing.
    pub fn patch(&self, data: &Value) -> Res<Value> {
        let changes = data["changes"].as_object().filter(|c| c.len() <= 100);
        let changes = changes.ok_or_else(|| WorkbenchError::bad("Invalid UI state patch."))?;
        let client = data["client"].as_str().unwrap_or("");
        let seq = data["seq"].as_i64().unwrap_or(0);
        require(client.len() <= 80 && seq >= 0, "Invalid draft revision.")?;
        let mut conn = self.open()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let newer = |key: &str| -> Res<bool> {
            if client.is_empty() {
                return Ok(true);
            }
            let old: Option<i64> = tx
                .query_row("SELECT seq FROM revisions WHERE key = ?1 AND client = ?2", params![key, client], |r| r.get(0))
                .optional()?;
            if old.is_some_and(|old| old >= seq) {
                return Ok(false);
            }
            tx.execute("INSERT OR REPLACE INTO revisions VALUES (?1, ?2, ?3)", params![key, client, seq])?;
            Ok(true)
        };
        for (key, value) in changes {
            let known = key.starts_with("freehand.") || STATE_KEYS.contains(&key.as_str());
            require(known && key.len() <= 200, "Unknown UI state key.")?;
            let text = match value {
                Value::Object(entries) => {
                    let old: Option<String> =
                        tx.query_row("SELECT value FROM ui WHERE key = ?1", [key], |r| r.get(0)).optional()?;
                    let mut merged: Map<String, Value> =
                        old.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
                    for (name, item) in entries {
                        if !newer(&format!("{key}\u{1f}{name}"))? {
                            continue;
                        }
                        if item.is_null() {
                            merged.remove(name);
                        } else {
                            merged.insert(name.clone(), item.clone());
                        }
                    }
                    Some(Value::Object(merged).to_string())
                }
                _ if !newer(key)? => continue,
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                _ => return Err(WorkbenchError::bad("UI state is too large or invalid.")),
            };
            match text {
                None => tx.execute("DELETE FROM ui WHERE key = ?1", [key])?,
                Some(text) => {
                    require(text.len() <= STATE_VALUE_MAX, "UI state is too large or invalid.")?;
                    tx.execute("INSERT OR REPLACE INTO ui VALUES (?1, ?2)", params![key, text])?
                }
            };
        }
        let total: i64 =
            tx.query_row("SELECT COALESCE(SUM(length(CAST(value AS BLOB))), 0) FROM ui", [], |r| r.get(0))?;
        require(total <= STATE_MAX, "Saved drafts exceed 96 MB. Remove some attachments before saving more.")?;
        tx.commit()?;
        Ok(json!({ "ok": true }))
    }
}

/// Where an action happens, worked out by the server: a conversation's folder, or a project of the sidebar.
pub struct Place {
    pub session: Option<String>,
    pub session_dir: Option<PathBuf>,
    pub cwd: PathBuf,
    pub project: Option<String>,
    /// The folders a turn is working in now.
    pub busy: Vec<PathBuf>,
}

impl Place {
    pub fn idle(&self) -> Res<()> {
        if self.busy.contains(&real(&self.cwd)) {
            return Err(WorkbenchError::new("This waits until the model is done.", 409));
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Workbench {
    pub state: StateStore,
    pub terminals: Mutex<HashMap<String, Arc<ConPtyTerminal>>>,
}

const TERMINALS_MAX: usize = 12;

impl Workbench {
    pub fn terminals_running(&self) -> bool {
        self.terminals.lock().unwrap().values().any(|t| t.is_alive())
    }

    /// Whether a conversation has a terminal still running; its ended ones are dropped when it has none.
    pub fn release(&self, owner: &str) -> bool {
        let mut all = self.terminals.lock().unwrap();
        let running = all.values().any(|t| t.owner == owner && t.is_alive());
        if !running {
            all.retain(|_, t| t.owner != owner);
        }
        running
    }

    pub fn close_all(&self) {
        let drained: Vec<_> = self.terminals.lock().unwrap().drain().map(|(_, v)| v).collect();
        for t in drained {
            t.close();
        }
    }

    pub fn get(&self, action: &str, query: &HashMap<String, String>, place: Option<&Place>) -> Res<Value> {
        let home = win::home_dir();
        let ask = |key: &str| query.get(key).map(String::as_str).unwrap_or("");
        match action {
            "state" => return Ok(Value::Object(self.state.read()?)),
            "health" => {
                let problem = session::read_settings().err();
                return Ok(json!({
                    "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(), "home": home,
                    "git": win::which_in_path("git.exe").is_some(), "disk_free": disk_free(&home),
                    "ui_bytes": fs::metadata(&self.state.db_path).map(|m| m.len()).unwrap_or(0),
                    "terminals": self.terminals.lock().unwrap().len(),
                    "config_ok": problem.is_none(), "config_error": problem,
                }));
            }
            "trash" => {
                let rows = sessions_in(&home.join("trash"));
                let row = |s: &session::SessionInfo| {
                    json!({ "id": s.id, "title": s.title, "cwd": s.cwd, "updated": s.updated_at })
                };
                return Ok(json!({ "items": rows.iter().map(row).collect::<Vec<_>>() }));
            }
            "workspaces" => return Ok(workspaces(&home)),
            "skills" => return Ok(json!({ "items": own_skills(&home) })),
            // no service here reports what is left of a plan
            "limits" => return Ok(json!({ "items": [] })),
            "git-summary" | "scripts" | "files" | "git" | "git-commit" | "git-diff" | "terminals" => {}
            _ => return Err(WorkbenchError::new("Not found.", 404)),
        }
        let place = place.ok_or_else(|| WorkbenchError::new("Open or create a conversation first.", 409))?;
        let cwd = &place.cwd;
        match action {
            "scripts" => Ok(json!({ "items": scripts(place.project.as_deref()), "project": place.project })),
            "git-summary" => gitflow::summary(cwd, ask("pr") != "0"),
            "git" => gitflow::status(cwd),
            "git-commit" => {
                let id = ask("commit");
                let hex = id.chars().all(|c| c.is_ascii_hexdigit());
                require((4..=64).contains(&id.len()) && hex, "Invalid commit ID.")?;
                let args = ["show", "--no-ext-diff", "--no-textconv", "--no-color", id, "--"];
                Ok(cut_patch(gitflow::git(&gitflow::git_root(cwd)?, &args)?))
            }
            "git-diff" => {
                let root = gitflow::git_root(cwd)?;
                let path = if ask("path").is_empty() { "." } else { ask("path") };
                let file = inside(&root, path, false)?;
                let patch = if ask("untracked") == "1" {
                    let small = fs::metadata(&file).is_ok_and(|m| m.is_file() && m.len() <= 1_000_000);
                    require(small, "This file is too large to show as a diff.")?;
                    match String::from_utf8(fs::read(&file).map_err(io_err)?) {
                        Ok(text) => text.lines().map(|l| format!("+{l}")).collect::<Vec<_>>().join("\n"),
                        Err(_) => "Binary file. Open the file preview instead.".into(),
                    }
                } else {
                    let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
                    if ask("staged") == "1" {
                        args.push("--cached");
                    }
                    args.extend(["--", path]);
                    gitflow::git(&root, &args)?
                };
                let mut out = cut_patch(patch);
                out["path"] = json!(path);
                Ok(out)
            }
            "files" => {
                let base = if ask("root") == "session" { place.session_dir.as_deref().unwrap_or(cwd) } else { cwd };
                files(&real(base), ask("path"))
            }
            _ => {
                let after = ask("after").parse().unwrap_or(0);
                let all = self.terminals.lock().unwrap();
                let mut own: Vec<_> = all
                    .values()
                    .filter(|t| Some(&t.owner) == place.session.as_ref() && (ask("id").is_empty() || ask("id") == t.id))
                    .collect();
                own.sort_by(|a, b| a.started.total_cmp(&b.started));
                Ok(json!({ "items": own.iter().map(|t| t.read(after)).collect::<Vec<_>>() }))
            }
        }
    }

    pub fn post(&self, action: &str, data: &Value, place: Option<&Place>) -> Res<Value> {
        let home = win::home_dir();
        match action {
            "state" => return self.state.patch(data),
            "restore" => return restore(&home, data),
            "purge" => return purge(&home, data),
            "cleanup" => return self.cleanup(&home, data),
            "skill" => return save_skill(&home, data),
            "repair-config" => {
                let broken = session::read_settings().is_err();
                require(data["confirm"] == true && broken, "Only an invalid config can be reset here.")?;
                let path = session::settings_path();
                let backup = path.with_file_name(format!("config.recovery-{}.json", (now_epoch() * 1000.0) as u64));
                fs::rename(&path, &backup).map_err(io_err)?;
                session::write_settings(&Map::new()).map_err(|e| WorkbenchError::new(e, 409))?;
                return Ok(json!({ "backup": backup }));
            }
            "scripts" | "terminal" | "git" | "open-folder" | "editor" => {}
            "advanced" | "endpoint-key" | "save-as" | "promote" | "limits-install" => {
                return Err(WorkbenchError::new("This is not available in the Windows port yet.", 404));
            }
            _ => return Err(WorkbenchError::new("Not found.", 404)),
        }
        let place = place.ok_or_else(|| WorkbenchError::new("Open or create a conversation first.", 409))?;
        match action {
            "scripts" => {
                let project = place.project.as_deref().ok_or_else(|| {
                    WorkbenchError::new("Project scripts belong to a project; this conversation has none.", 409)
                })?;
                Ok(json!({ "items": save_scripts(project, &data["items"])? }))
            }
            "terminal" => self.terminal(data, place),
            "git" => {
                place.idle()?;
                gitflow::act(&place.cwd, data, &place.busy)
            }
            "open-folder" => {
                Command::new("explorer.exe").arg(&place.cwd).spawn().map_err(io_err)?;
                Ok(json!({ "ok": true }))
            }
            _ => {
                let raw = data["path"].as_str().filter(|p| !p.is_empty()).unwrap_or(".");
                let target = inside(&place.cwd, raw, true)?;
                open_editor(data["editor"].as_str().unwrap_or("code"), &target, data["line"].as_u64().unwrap_or(1))?;
                Ok(json!({ "ok": true }))
            }
        }
    }

    fn terminal(&self, data: &Value, place: &Place) -> Res<Value> {
        let owner = place.session.as_deref();
        let owner = owner.ok_or_else(|| WorkbenchError::new("Open or create a conversation first.", 409))?;
        let size = |key: &str, default: i64| data[key].as_i64().unwrap_or(default).clamp(2, 500) as i16;
        if data["action"] == "start" {
            let mut all = self.terminals.lock().unwrap();
            if all.len() >= TERMINALS_MAX {
                let said = format!("Close a terminal before opening another (maximum {TERMINALS_MAX}).");
                return Err(WorkbenchError::new(said, 409));
            }
            let command = data["command"].as_str().unwrap_or("").trim();
            require(command.len() <= 4000, "A script is one command line of up to 4000 characters.")?;
            let mut term = ConPtyTerminal::spawn(&place.cwd, owner, size("rows", 30), size("cols", 100))
                .map_err(|e| WorkbenchError::new(format!("The terminal could not be started: {e}"), 409))?;
            term.name = data["name"].as_str().unwrap_or("").chars().take(60).collect();
            if !command.is_empty() {
                term.write(&format!("{command}\r")).map_err(|e| WorkbenchError::new(e, 409))?;
            }
            let shown = term.read(0);
            all.insert(term.id.clone(), Arc::new(term));
            return Ok(shown);
        }
        let id = data["id"].as_str().unwrap_or("");
        let term = self.terminals.lock().unwrap().get(id).filter(|t| t.owner == owner).cloned();
        let term = term.ok_or_else(|| WorkbenchError::new("No such terminal in this session.", 404))?;
        match data["action"].as_str().unwrap_or("") {
            "input" => {
                let text = data["text"].as_str().ok_or_else(|| WorkbenchError::bad("Terminal input must be text."))?;
                term.write(text).map_err(|e| WorkbenchError::new(e, 409))?;
            }
            "resize" => term.resize(size("rows", 30), size("cols", 100)),
            "close" => {
                term.close();
                self.terminals.lock().unwrap().remove(id);
            }
            _ => return Err(WorkbenchError::bad("Unknown terminal operation.")),
        }
        Ok(json!({ "ok": true }))
    }

    /// Deletes a workspace (the folder of a conversation without a project) that no session uses any more.
    fn cleanup(&self, home: &Path, data: &Value) -> Res<Value> {
        let id = data["id"].as_str().unwrap_or("");
        let plain = matches!(Path::new(id).components().collect::<Vec<_>>()[..], [Component::Normal(_)]);
        require(plain, "Select a workspace.")?;
        require(data["confirm"] == id, "Type the workspace ID to confirm removal.")?;
        let root = real(&home.join("workspaces"));
        let path = inside(&root, id, true)?;
        require(path.parent() == Some(&root) && path.is_dir(), "Select a workspace.")?;
        let used = ["sessions", "trash"]
            .iter()
            .any(|at| sessions_in(&home.join(at)).iter().any(|s| same_folder(s.cwd.as_deref(), &path)));
        let open = self.terminals.lock().unwrap().values().any(|t| t.is_alive() && same_folder(Some(&t.cwd), &path));
        if used || open {
            let said = "This workspace is still owned by sessions (including Trash). Restore or remove them first.";
            return Err(WorkbenchError::new(said, 409));
        }
        fs::remove_dir_all(&path).map_err(io_err)?;
        Ok(json!({ "ok": true }))
    }
}

pub fn cut_patch(patch: String) -> Value {
    let cut = patch.chars().nth(400_000).is_some();
    let patch: String = if cut { patch.chars().take(400_000).collect() } else { patch };
    json!({ "patch": patch, "cut": cut })
}

fn workspaces(home: &Path) -> Value {
    let mut owners: Vec<(session::SessionInfo, bool)> = Vec::new();
    owners.extend(sessions_in(&home.join("sessions")).into_iter().map(|s| (s, false)));
    owners.extend(sessions_in(&home.join("trash")).into_iter().map(|s| (s, true)));
    let mut rows = Vec::new();
    for entry in fs::read_dir(home.join("workspaces")).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = real(&entry.path());
        let (bytes, files, partial) = inventory(&path);
        let own: Vec<Value> = owners
            .iter()
            .filter(|(s, _)| same_folder(s.cwd.as_deref(), &path))
            .map(|(s, trash)| json!({ "id": s.id, "title": s.title, "trash": trash }))
            .collect();
        rows.push(json!({
            "id": entry.file_name().to_string_lossy(), "path": path, "bytes": bytes, "files": files,
            "partial": partial, "owners": own,
        }));
    }
    json!({ "items": rows, "free": disk_free(home) })
}

fn files(base: &Path, raw: &str) -> Res<Value> {
    let folder = inside(base, if raw.is_empty() { "." } else { raw }, true)?;
    require(folder.is_dir(), "Select a directory.")?;
    let mut rows = Vec::new();
    for entry in fs::read_dir(&folder).map_err(io_err)?.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(meta) = fs::metadata(&path) else { continue };
        let linked = entry.file_type().is_ok_and(|t| t.is_symlink());
        if name == ".git" || (linked && !real(&path).starts_with(base)) {
            continue;
        }
        let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        rows.push(json!({
            "name": name, "path": slash(&path), "directory": meta.is_dir(), "bytes": meta.len(),
            "modified": modified.map_or(0.0, |t| t.as_secs_f64()), "symlink": linked,
        }));
    }
    rows.sort_by_key(|r| (r["directory"] != true, r["name"].as_str().unwrap_or("").to_lowercase()));
    let cut = rows.len() > 2000;
    rows.truncate(2000);
    Ok(json!({ "root": slash(base), "folder": slash(&folder), "items": rows, "cut": cut }))
}

/// Opens a file or folder in one of the editors the page offers. `code` and the like are `.cmd` files on Windows.
pub fn open_editor(editor: &str, target: &Path, line: u64) -> Res<()> {
    require(["code", "cursor", "windsurf", "zed"].contains(&editor), "Choose a supported editor.")?;
    let found = ["exe", "cmd"].iter().find_map(|ext| win::which_in_path(&format!("{editor}.{ext}")));
    let program = found.ok_or_else(|| WorkbenchError::new(format!("Could not start {editor}. Is it installed?"), 409))?;
    let path = target.to_string_lossy();
    let at = format!("{path}:{}", line.max(1));
    let args = if target.is_file() && editor != "zed" { vec!["--goto", &at] } else { vec![&*path] };
    gitflow::run(&win::home_dir(), &program.to_string_lossy(), &args, 20).map(drop)
}

fn own_skills(home: &Path) -> Vec<Value> {
    let mut rows = Vec::new();
    for entry in fs::read_dir(home.join("skills")).into_iter().flatten().flatten() {
        let path = entry.path().join("SKILL.md");
        let linked = [entry.path(), path.clone()].iter().any(|p| p.is_symlink());
        if linked || fs::metadata(&path).map_or(true, |m| m.len() > 1_000_000) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&path) {
            rows.push(json!({ "name": entry.file_name().to_string_lossy(), "text": text, "path": path }));
        }
    }
    rows.sort_by_key(|r| r["name"].as_str().unwrap_or("").to_string());
    rows
}

fn save_skill(home: &Path, data: &Value) -> Res<Value> {
    let name = data["name"].as_str().unwrap_or("");
    let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    let starts = name.starts_with(|c: char| c.is_ascii_alphanumeric());
    require(
        plain && starts && name.len() <= 81 && !name.ends_with('.'),
        "Use letters, numbers, dots, underscores or dashes for the skill name.",
    )?;
    let dir = home.join("skills").join(name);
    let target = dir.join("SKILL.md");
    require(!dir.is_symlink() && !target.is_symlink(), "A linked skill cannot be edited here.")?;
    if data["remove"] == true {
        require(data["confirm"] == true, "Confirm removal.")?;
        fs::remove_file(&target).map_err(io_err)?;
        let _ = fs::remove_dir(&dir);
        return Ok(json!({ "ok": true }));
    }
    let text = data["text"].as_str().unwrap_or("");
    require(!text.is_empty() && text.len() <= 1_000_000, "Skill text is empty or too large.")?;
    if target.exists() && data["replace"] != true {
        return Err(WorkbenchError::new("This skill exists. Confirm replacement.", 409));
    }
    fs::create_dir_all(&dir).map_err(io_err)?;
    win::atomic_write(&target, text.as_bytes()).map_err(io_err)?;
    Ok(json!({ "ok": true }))
}

/// The person's own commands for a project, from their config.json and never from the repository.
fn scripts(project: Option<&str>) -> Vec<Value> {
    let saved = session::load_settings().remove("project_scripts").unwrap_or_default();
    let items = project.and_then(|p| saved[p].as_array().cloned()).unwrap_or_default();
    items.into_iter().filter(Value::is_object).collect()
}

fn save_scripts(project: &str, items: &Value) -> Res<Vec<Value>> {
    let items = items.as_array().filter(|i| i.len() <= 30);
    let items = items.ok_or_else(|| WorkbenchError::bad("Save up to 30 scripts."))?;
    let mut clean = Vec::new();
    for item in items {
        let text = |key: &str| item[key].as_str().unwrap_or("").trim();
        let (name, command) = (text("name"), text("command"));
        let ok = !name.is_empty() && !command.is_empty() && !command.contains('\n');
        require(
            ok && name.chars().count() <= 60 && command.len() <= 4000,
            "Each script needs a name (up to 60 characters) and one command line.",
        )?;
        clean.push(json!({ "name": name, "command": command, "setup": item["setup"] == true }));
    }
    let refused = |e: String| WorkbenchError::new(e, 409);
    let mut saved = session::read_settings().map_err(refused)?.remove("project_scripts").unwrap_or_default();
    if !saved.is_object() {
        saved = json!({});
    }
    saved[project] = json!(clean);
    session::save_setting("project_scripts", saved).map_err(refused)?;
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home_with_trash(id: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        for d in ["sessions/live", &format!("trash/{id}/.state")] {
            fs::create_dir_all(home.path().join(d)).unwrap();
        }
        fs::write(home.path().join("sessions/live/session.json"), "{}").unwrap();
        fs::write(home.path().join(format!("trash/{id}/session.json")), "{}").unwrap();
        // what `..` and an empty id would reach must not pass for a session by accident
        fs::write(home.path().join("session.json"), "{}").unwrap();
        fs::write(home.path().join("trash/session.json"), "{}").unwrap();
        home
    }

    #[test]
    fn trash_ids_outside_the_trash_are_refused_and_nothing_moves() {
        let home = home_with_trash("20260101-000000-abcdef");
        for id in ["", ".", "..", "...", "../sessions/live", "..\\sessions\\live", "C:\\", "C:", "a/b", "missing",
            "20260101-000000-abcdef.", "20260101-000000-abcdef "] {
            let data = json!({ "id": id, "confirm": id });
            assert!(purge(home.path(), &data).is_err(), "purge accepted {id:?}");
            assert!(restore(home.path(), &data).is_err(), "restore accepted {id:?}");
        }
        assert!(purge(home.path(), &json!({})).is_err());
        assert!(purge(home.path(), &json!({ "id": 5, "confirm": 5 })).is_err());
        assert!(home.path().join("sessions/live/session.json").is_file());
        assert!(home.path().join("trash/20260101-000000-abcdef/session.json").is_file());
    }

    #[test]
    fn purge_needs_the_id_typed_and_restore_never_overwrites() {
        let home = home_with_trash("gone");
        assert!(purge(home.path(), &json!({ "id": "gone" })).is_err());
        assert!(purge(home.path(), &json!({ "id": "gone", "confirm": "other" })).is_err());
        fs::create_dir_all(home.path().join("sessions/gone")).unwrap();
        assert_eq!(restore(home.path(), &json!({ "id": "gone" })).unwrap_err().status, 409);
        fs::remove_dir(home.path().join("sessions/gone")).unwrap();
        assert_eq!(restore(home.path(), &json!({ "id": "gone" })).unwrap(), json!({ "id": "gone" }));
        assert!(home.path().join("sessions/gone/session.json").is_file());

        let home = home_with_trash("gone");
        purge(home.path(), &json!({ "id": "gone", "confirm": "gone" })).unwrap();
        assert!(!home.path().join("trash/gone").exists());
    }

    fn place(cwd: &Path, owner: &str) -> Place {
        Place { session: Some(owner.into()), session_dir: None, cwd: real(cwd), project: None, busy: Vec::new() }
    }

    #[test]
    fn unknown_actions_are_errors_and_folder_actions_need_a_place() {
        let wb = Workbench::default();
        assert_eq!(wb.post("no-such-action", &json!({}), None).unwrap_err().status, 404);
        assert_eq!(wb.get("no-such-action", &HashMap::new(), None).unwrap_err().status, 404);
        assert_eq!(wb.get("git", &HashMap::new(), None).unwrap_err().status, 409);
        assert_eq!(wb.post("terminal", &json!({ "action": "start" }), None).unwrap_err().status, 409);
    }

    #[test]
    fn paths_stay_inside_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("in/sub")).unwrap();
        fs::write(dir.path().join("out.txt"), "x").unwrap();
        let root = dir.path().join("in");
        for raw in ["..", "../out.txt", "..\\out.txt", "C:\\Windows", "/Windows", "sub/../../out.txt", "../none.txt"] {
            assert_eq!(inside(&root, raw, true).unwrap_err().status, 403, "{raw}");
            assert!(inside(&root, raw, false).is_err(), "{raw}");
        }
        assert!(inside(&root, "a\0b", false).is_err());
        assert_eq!(inside(&root, "sub", true).unwrap(), real(&root).join("sub"));
        assert_eq!(inside(&root, "gone", true).unwrap_err().status, 404);
        assert!(inside(&root, "sub/gone.txt", false).is_ok());
    }

    #[test]
    fn interface_state_is_strings_merged_by_entry_and_ordered_by_tab() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore { db_path: dir.path().join("workbench.sqlite3") };
        let save = |changes: Value, client: &str, seq: u64| {
            store.patch(&json!({ "changes": changes, "client": client, "seq": seq }))
        };
        let drafts = || -> Value {
            serde_json::from_str(store.read().unwrap()["freehand.drafts"].as_str().unwrap()).unwrap()
        };
        let first = json!({ "theme": "light", "freehand.drafts": { "a": "1" } });
        assert_eq!(save(first, "t1", 2).unwrap(), json!({ "ok": true }));
        save(json!({ "freehand.drafts": { "b": "2" } }), "t2", 1).unwrap();
        assert_eq!(drafts(), json!({ "a": "1", "b": "2" }));
        save(json!({ "freehand.drafts": { "a": "late" } }), "t1", 1).unwrap();
        save(json!({ "freehand.drafts": { "b": null } }), "t2", 2).unwrap();
        assert_eq!(drafts(), json!({ "a": "1" }));
        assert_eq!(store.read().unwrap()["theme"], "light");
        save(json!({ "theme": null }), "t1", 3).unwrap();
        assert!(!store.read().unwrap().contains_key("theme"));
        assert!(save(json!({ "token": "x" }), "t1", 4).is_err());
        assert!(save(json!({ "theme": 5 }), "t1", 4).is_err());
        assert!(store.patch(&json!({ "theme": "dark" })).is_err());
    }

    #[test]
    fn a_terminal_speaks_the_page_protocol_and_belongs_to_its_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let wb = Workbench::default();
        let (mine, other) = (place(dir.path(), "s1"), place(dir.path(), "s2"));
        let t = wb.post("terminal", &json!({ "action": "start" }), Some(&mine)).unwrap();
        let id = t["id"].as_str().unwrap().to_string();
        // the value, not the typed text, in cmd, PowerShell or bash
        let input = json!({ "action": "input", "id": id, "text": "echo pty_%OS%_$env:OS\r" });
        assert_eq!(wb.post("terminal", &input, Some(&other)).unwrap_err().status, 404);
        wb.post("terminal", &json!({ "action": "resize", "id": id, "rows": 24, "cols": 80 }), Some(&mine)).unwrap();
        wb.post("terminal", &input, Some(&mine)).unwrap();
        let ask = HashMap::from([("id".to_string(), id.clone())]);
        let mut seen = String::new();
        for _ in 0..100 {
            let items = wb.get("terminals", &ask, Some(&mine)).unwrap()["items"].clone();
            seen = items[0]["output"].as_str().unwrap().to_string();
            if seen.contains("Windows_NT") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(seen.contains("Windows_NT"), "{seen:?}");
        assert_eq!(wb.get("terminals", &HashMap::new(), Some(&other)).unwrap()["items"], json!([]));
        assert!(wb.post("terminal", &json!({ "action": "open", "id": id }), Some(&mine)).is_err());
        wb.post("terminal", &json!({ "action": "close", "id": id }), Some(&mine)).unwrap();
        assert_eq!(wb.get("terminals", &HashMap::new(), Some(&mine)).unwrap()["items"], json!([]));
    }

    #[test]
    fn files_are_listed_folders_first_with_slash_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("z")).unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join("a.txt"), "hi").unwrap();
        let wb = Workbench::default();
        let out = wb.get("files", &HashMap::new(), Some(&place(dir.path(), "s"))).unwrap();
        let names: Vec<_> = out["items"].as_array().unwrap().iter().map(|i| i["name"].clone()).collect();
        assert_eq!(names, ["z", "a.txt"]);
        let root = out["root"].as_str().unwrap();
        assert_eq!(out["items"][1]["path"], format!("{root}/a.txt"));
    }
}
