//! Developer workbench state (SQLite `workbench.sqlite3`), ConPTY terminal manager, workspace files, & gitflow.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use freehand_core::win;
use freehand_session::{connections, session};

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

impl StateStore {
    fn open(&self) -> Result<Connection, WorkbenchError> {
        if let Some(p) = self.db_path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let conn = Connection::open(&self.db_path)
            .map_err(|e| WorkbenchError::bad(format!("SQLite error: {e}")))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .map_err(|e| WorkbenchError::bad(e.to_string()))?;
        Ok(conn)
    }

    pub fn read(&self) -> Result<serde_json::Map<String, Value>, WorkbenchError> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare("SELECT key, value FROM kv")
            .map_err(|e| WorkbenchError::bad(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| WorkbenchError::bad(e.to_string()))?;
        let mut out = serde_json::Map::new();
        for row in rows.flatten() {
            let val: Value = serde_json::from_str(&row.1).unwrap_or(Value::String(row.1));
            out.insert(row.0, val);
        }
        Ok(out)
    }

    pub fn update(&self, changes: &serde_json::Map<String, Value>) -> Result<serde_json::Map<String, Value>, WorkbenchError> {
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(|e| WorkbenchError::bad(e.to_string()))?;
        for (k, v) in changes {
            if v.is_null() {
                tx.execute("DELETE FROM kv WHERE key = ?1", params![k])
                    .map_err(|e| WorkbenchError::bad(e.to_string()))?;
            } else {
                let s = serde_json::to_string(v).unwrap_or_else(|_| "null".into());
                tx.execute(
                    "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![k, s],
                )
                .map_err(|e| WorkbenchError::bad(e.to_string()))?;
            }
        }
        tx.commit().map_err(|e| WorkbenchError::bad(e.to_string()))?;
        self.read()
    }
}

pub struct Workbench {
    pub default_cwd: PathBuf,
    pub state: StateStore,
    pub terminals: Arc<Mutex<HashMap<String, Arc<ConPtyTerminal>>>>,
}

impl Workbench {
    pub fn new(default_cwd: PathBuf) -> Self {
        Self {
            default_cwd,
            state: StateStore::default(),
            terminals: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn terminals_running(&self) -> bool {
        self.terminals
            .lock()
            .unwrap()
            .values()
            .any(|t| t.is_alive())
    }

    pub fn close_all(&self) {
        let drained: Vec<Arc<ConPtyTerminal>> =
            self.terminals.lock().unwrap().drain().map(|(_, v)| v).collect();
        for t in drained {
            t.close();
        }
    }

    pub fn get(&self, action: &str, query: &HashMap<String, String>) -> Result<Value, WorkbenchError> {
        let cwd = query
            .get("cwd")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_cwd.clone());

        match action {
            "state" => Ok(Value::Object(self.state.read()?)),
            "connections" => Ok(json!({ "connections": connections::list_connections() })),
            "model-metadata" => Ok(freehand_session::catalog::metadata_root().clone()),
            "skills" => Ok(json!({ "skills": session::skills(&cwd, session::trust(&cwd) == Some(true)) })),
            "git" => Ok(gitflow::summary(&cwd)),
            "git-diff" => {
                let staged = query.get("staged").map(String::as_str) == Some("1");
                let patch = gitflow::diff_patch(&cwd, staged).unwrap_or_default();
                Ok(json!({ "diff": patch }))
            }
            "workspaces" => {
                let wts = gitflow::list_worktrees(&cwd).unwrap_or_default();
                Ok(json!({ "worktrees": wts }))
            }
            "files" => {
                let target = query
                    .get("path")
                    .map(|p| cwd.join(p))
                    .unwrap_or_else(|| cwd.clone());
                let mut rows = Vec::new();
                if let Ok(rd) = fs::read_dir(&target) {
                    for e in rd.flatten().take(500) {
                        let meta = e.metadata().ok();
                        let name = e.file_name().to_string_lossy().into_owned();
                        if name == ".git" {
                            continue;
                        }
                        rows.push(json!({
                            "name": name,
                            "dir": meta.as_ref().is_some_and(|m| m.is_dir()),
                            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
                        }));
                    }
                }
                Ok(json!({ "entries": rows, "cwd": target }))
            }
            "terminals" => {
                let guard = self.terminals.lock().unwrap();
                let list: Vec<Value> = guard.values().map(|t| t.read(0)).collect();
                Ok(json!({ "terminals": list }))
            }
            "health" => Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "platform": "windows-rust-native",
                "home": win::home_dir(),
                "shell": win::resolve_shell().executable,
            })),
            "trash" => {
                let root = win::home_dir().join("trash");
                let mut items = Vec::new();
                if let Ok(rd) = fs::read_dir(&root) {
                    for e in rd.flatten() {
                        if e.path().is_dir() {
                            items.push(json!({ "id": e.file_name().to_string_lossy() }));
                        }
                    }
                }
                Ok(json!({ "items": items }))
            }
            _ => Err(WorkbenchError::new("Not found.", 404)),
        }
    }

    pub fn post(&self, action: &str, data: &Value) -> Result<Value, WorkbenchError> {
        let cwd = data
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_cwd.clone());

        match action {
            "state" => {
                let obj = data
                    .get("changes")
                    .and_then(Value::as_object)
                    .or_else(|| data.as_object())
                    .cloned()
                    .unwrap_or_default();
                Ok(Value::Object(self.state.update(&obj)?))
            }
            "terminal" => {
                let op = data.get("op").and_then(Value::as_str).unwrap_or("open");
                match op {
                    "open" => {
                        let owner = data.get("owner").and_then(Value::as_str).unwrap_or("");
                        let rows = data.get("rows").and_then(Value::as_i64).unwrap_or(30) as i16;
                        let cols = data.get("cols").and_then(Value::as_i64).unwrap_or(100) as i16;
                        let term = Arc::new(
                            ConPtyTerminal::spawn(&cwd, owner, rows, cols)
                                .map_err(|e| WorkbenchError::bad(format!("ConPTY failed: {e}")))?,
                        );
                        let id = term.id.clone();
                        let snap = term.read(0);
                        self.terminals.lock().unwrap().insert(id, term);
                        Ok(snap)
                    }
                    "read" => {
                        let id = data.get("id").and_then(Value::as_str).unwrap_or("");
                        let after = data.get("after").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let guard = self.terminals.lock().unwrap();
                        let term = guard.get(id).ok_or_else(|| WorkbenchError::bad("Terminal not found"))?;
                        Ok(term.read(after))
                    }
                    "write" => {
                        let id = data.get("id").and_then(Value::as_str).unwrap_or("");
                        let text = data.get("text").and_then(Value::as_str).unwrap_or("");
                        let guard = self.terminals.lock().unwrap();
                        let term = guard.get(id).ok_or_else(|| WorkbenchError::bad("Terminal not found"))?;
                        term.write(text).map_err(WorkbenchError::bad)?;
                        Ok(json!({ "ok": true }))
                    }
                    "resize" => {
                        let id = data.get("id").and_then(Value::as_str).unwrap_or("");
                        let rows = data.get("rows").and_then(Value::as_i64).unwrap_or(30) as i16;
                        let cols = data.get("cols").and_then(Value::as_i64).unwrap_or(100) as i16;
                        if let Some(term) = self.terminals.lock().unwrap().get(id) {
                            term.resize(rows, cols);
                        }
                        Ok(json!({ "ok": true }))
                    }
                    "close" => {
                        let id = data.get("id").and_then(Value::as_str).unwrap_or("");
                        if let Some(term) = self.terminals.lock().unwrap().remove(id) {
                            term.close();
                        }
                        Ok(json!({ "ok": true }))
                    }
                    _ => Err(WorkbenchError::bad("Unknown terminal op")),
                }
            }
            "git-commit" => {
                let msg = data
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| WorkbenchError::bad("Commit message required"))?;
                gitflow::commit_all(&cwd, msg).map_err(WorkbenchError::bad)
            }
            "git" => {
                let op = data.get("op").and_then(Value::as_str).unwrap_or("");
                if op == "push" {
                    let msg = gitflow::push(&cwd).map_err(WorkbenchError::bad)?;
                    return Ok(json!({ "ok": true, "output": msg }));
                }
                Ok(gitflow::summary(&cwd))
            }
            "open-folder" => {
                let _ = std::process::Command::new("explorer.exe").arg(&cwd).spawn();
                Ok(json!({ "ok": true }))
            }
            "restore" => restore(&win::home_dir(), data),
            "purge" => purge(&win::home_dir(), data),
            _ => Err(WorkbenchError::new("Not found.", 404)),
        }
    }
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

    #[test]
    fn unknown_actions_are_errors() {
        let wb = Workbench::new(PathBuf::from("."));
        assert_eq!(wb.post("no-such-action", &json!({})).unwrap_err().status, 404);
        assert_eq!(wb.get("no-such-action", &HashMap::new()).unwrap_err().status, 404);
    }

    #[test]
    fn sqlite_workbench_state_persists_and_deletes_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore {
            db_path: dir.path().join("workbench.sqlite3"),
        };
        let mut ch = serde_json::Map::new();
        ch.insert("theme".into(), json!("light"));
        let res = store.update(&ch).unwrap();
        assert_eq!(res.get("theme"), Some(&json!("light")));
        ch.insert("theme".into(), Value::Null);
        let res2 = store.update(&ch).unwrap();
        assert!(!res2.contains_key("theme"));
    }
}
