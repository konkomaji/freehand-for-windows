//! Web background server state (`~/.freehand/web.json`) and stop helper.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use freehand_core::win;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebState {
    pub pid: u32,
    pub url: String,
    pub port: u16,
    pub token: String,
}

pub fn state_path() -> PathBuf {
    win::home_dir().join("web.json")
}

pub fn read_running() -> Option<WebState> {
    let raw = fs::read_to_string(state_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_running(st: &WebState) -> std::io::Result<()> {
    win::atomic_write_json(&state_path(), &serde_json::to_value(st).unwrap())
}

pub fn clear_running() {
    let _ = fs::remove_file(state_path());
}
