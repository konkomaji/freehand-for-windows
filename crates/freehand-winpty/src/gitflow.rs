//! Git repository status, diff, commit, push, worktrees, and merge-back operations.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("core.quotePath=false")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to invoke git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn summary(cwd: &Path) -> Value {
    let Ok(root) = git(cwd, &["rev-parse", "--show-toplevel"]) else {
        return json!({ "git": false });
    };
    let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let status_out = git(cwd, &["status", "--porcelain=v1"]).unwrap_or_default();
    let changed: Vec<Value> = status_out
        .lines()
        .filter(|l| l.len() >= 3)
        .map(|l| json!({ "status": l[..2].trim(), "path": l[3..].trim() }))
        .collect();
    let dirty = !changed.is_empty();
    json!({
        "git": true,
        "root": root.trim(),
        "branch": branch,
        "dirty": dirty,
        "changes": changed,
    })
}

pub fn diff_patch(cwd: &Path, staged: bool) -> Result<String, String> {
    if staged {
        git(cwd, &["diff", "--staged"])
    } else {
        git(cwd, &["diff"])
    }
}

pub fn commit_all(cwd: &Path, message: &str) -> Result<Value, String> {
    git(cwd, &["add", "-A"])?;
    git(cwd, &["commit", "-m", message])?;
    Ok(summary(cwd))
}

pub fn push(cwd: &Path) -> Result<String, String> {
    git(cwd, &["push"])
}

pub fn list_worktrees(cwd: &Path) -> Result<Vec<Value>, String> {
    let raw = git(cwd, &["worktree", "list", "--porcelain"])?;
    let mut trees = Vec::new();
    let mut cur = serde_json::Map::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                trees.push(Value::Object(std::mem::take(&mut cur)));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(' ') {
            cur.insert(k.to_string(), json!(v.trim()));
        } else {
            cur.insert(line.to_string(), json!(true));
        }
    }
    if !cur.is_empty() {
        trees.push(Value::Object(cur));
    }
    Ok(trees)
}

pub fn new_worktree(cwd: &Path, branch: &str, base: Option<&str>) -> Result<PathBuf, String> {
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?.trim());
    let slug: String = branch
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let target = root
        .parent()
        .unwrap_or(&root)
        .join(format!("{}-{}", root.file_name().unwrap().to_string_lossy(), slug));
    let target_s = target.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "add", "-b", branch, &target_s];
    if let Some(b) = base.filter(|s| !s.is_empty()) {
        args.push(b);
    }
    git(&root, &args)?;
    Ok(target)
}
