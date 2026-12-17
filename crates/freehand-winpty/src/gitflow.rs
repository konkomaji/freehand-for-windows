//! Git for the web page: the repository's summary and its one offered action, the status the Git panel shows, and the
//! operations a person starts there. Nothing here runs for the model. Follows upstream's `gitflow.py` and the Git part
//! of `workbench.py`.

use std::collections::HashMap;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use freehand_core::win;
use serde_json::{json, Value};

use crate::workbench::{real, require, slash, WorkbenchError};

type Res<T> = Result<T, WorkbenchError>;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PR_TTL: Duration = Duration::from_secs(60);

/// Runs a program and returns what it printed. Its whole process tree is ended when the time is up.
pub fn run(cwd: &Path, program: &str, args: &[&str], timeout_s: u64) -> Res<String> {
    let mut cmd = Command::new(program);
    for (key, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")) {
        cmd.env_remove(key);
    }
    let start = || WorkbenchError::new(format!("Could not start {program}. Is it installed?"), 409);
    let mut child = cmd
        .args(args)
        .current_dir(cwd)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|_| start())?;
    let job = win::JobGuard::new().map_err(|_| start())?;
    let _ = job.assign(&child);
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = drain(Box::new(child.stdout.take().expect("piped")));
    let err = drain(Box::new(child.stderr.take().expect("piped")));
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let status = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status;
        }
        if Instant::now() > deadline {
            job.terminate(1);
            let _ = child.wait();
            let said = "The operation timed out. Check the terminal before trying it again.";
            return Err(WorkbenchError::new(said, 409));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if !status.success() {
        let said = [err.trim(), out.trim(), "The operation failed."].into_iter().find(|s| !s.is_empty()).unwrap_or("");
        let cut = said.chars().count().saturating_sub(4000);
        return Err(WorkbenchError::new(said.chars().skip(cut).collect::<String>(), 409));
    }
    Ok(out)
}

pub fn git_for(cwd: &Path, args: &[&str], timeout_s: u64) -> Res<String> {
    let mut all = vec!["-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "-c", "credential.interactive=false"];
    all.extend_from_slice(args);
    run(cwd, "git", &all, timeout_s)
}

pub fn git(cwd: &Path, args: &[&str]) -> Res<String> {
    git_for(cwd, args, 20)
}

fn attempt(cwd: &Path, args: &[&str]) -> String {
    git(cwd, args).map(|s| s.trim().to_string()).unwrap_or_default()
}

pub fn git_root(cwd: &Path) -> Res<PathBuf> {
    Ok(real(Path::new(git(cwd, &["rev-parse", "--show-toplevel"])?.trim())))
}

fn lines(text: &str) -> Vec<String> {
    text.lines().filter(|l| !l.is_empty()).map(ToOwned::to_owned).collect()
}

fn branches(root: &Path) -> Vec<String> {
    let args = ["for-each-ref", "--sort=-committerdate", "--format=%(refname:short)", "refs/heads"];
    lines(&attempt(root, &args))
}

/// Commits ahead of and behind the upstream branch; everything is ahead while there is none.
fn distance(root: &Path, upstream: &str) -> (u64, u64) {
    if upstream.is_empty() {
        return (attempt(root, &["rev-list", "--count", "HEAD"]).parse().unwrap_or(0), 0);
    }
    let out = attempt(root, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]);
    let mut counts = out.split_whitespace().map(|n| n.parse().unwrap_or(0));
    (counts.next().unwrap_or(0), counts.next().unwrap_or(0))
}

/// The web page of a GitHub-like remote, for its compare page. None for anything else, a local path included.
fn web_url(remote: &str) -> Option<String> {
    let remote = remote.trim().trim_end_matches('/');
    let remote = remote.strip_suffix(".git").unwrap_or(remote);
    let (host, path) = match remote.split_once("://") {
        Some(("https" | "ssh", rest)) => {
            let (host, path) = rest.split_once('/')?;
            (host.rsplit('@').next()?.split(':').next()?, path)
        }
        Some(_) => return None,
        None => {
            let (_, rest) = remote.split_once('@')?;
            rest.split_once(':')?
        }
    };
    let word = |s: &str, more: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || more.contains(c));
    (word(host, "._-") && word(path, "._-/")).then(|| format!("https://{host}/{path}"))
}

fn default_branch(root: &Path, remote: &str, branches: &[String]) -> String {
    if !remote.is_empty() {
        let head = attempt(root, &["symbolic-ref", "--quiet", "--short", &format!("refs/remotes/{remote}/HEAD")]);
        if let Some((_, name)) = head.split_once('/') {
            return name.to_string();
        }
    }
    let known = ["main", "master", "trunk"].into_iter().find(|b| branches.iter().any(|x| x == b));
    known.unwrap_or("").to_string()
}

type PrCache = HashMap<(PathBuf, String), (Instant, Value)>;
static PRS: LazyLock<Mutex<PrCache>> = LazyLock::new(Default::default);

fn has_gh() -> bool {
    win::which_in_path("gh.exe").is_some()
}

/// The branch's pull request, through the GitHub CLI. Kept for a minute: the header asks after every turn.
fn pull_request(root: &Path, branch: &str) -> Value {
    if branch.is_empty() || branch.starts_with('-') || !has_gh() {
        return Value::Null;
    }
    let key = (root.to_path_buf(), branch.to_string());
    if let Some((at, found)) = PRS.lock().unwrap().get(&key) {
        if at.elapsed() < PR_TTL {
            return found.clone();
        }
    }
    let found = run(root, "gh", &["pr", "view", branch, "--json", "number,url,state,title"], 8)
        .ok()
        .and_then(|out| serde_json::from_str::<Value>(&out).ok())
        .filter(|v| v["url"].is_string())
        .unwrap_or(Value::Null);
    PRS.lock().unwrap().insert(key, (Instant::now(), found.clone()));
    found
}

pub fn main_worktree(root: &Path) -> PathBuf {
    let out = attempt(root, &["worktree", "list", "--porcelain"]);
    match out.lines().next().and_then(|l| l.strip_prefix("worktree ")) {
        Some(path) => real(Path::new(path)),
        None => root.to_path_buf(),
    }
}

/// What the header and the composer show about the repository `cwd` is in, and the one action offered.
pub fn summary(cwd: &Path, pr: bool) -> Res<Value> {
    let Ok(root) = git_root(cwd) else {
        return Ok(json!({ "repo": false }));
    };
    let branch = attempt(&root, &["branch", "--show-current"]);
    let files = status_rows(&root)?;
    let remotes = lines(&attempt(&root, &["remote"]));
    let upstream = attempt(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    let (ahead, behind) = if branch.is_empty() { (0, 0) } else { distance(&root, &upstream) };
    let remote = match upstream.split_once('/') {
        Some((remote, _)) => remote.to_string(),
        None => remotes.iter().find(|r| *r == "origin").or(remotes.first()).cloned().unwrap_or_default(),
    };
    let branches = branches(&root);
    let base = default_branch(&root, &remote, &branches);
    let main = main_worktree(&root);
    let web = if remote.is_empty() { None } else { web_url(&attempt(&root, &["remote", "get-url", &remote])) };
    let found = if pr && !remote.is_empty() && branch != base { pull_request(&root, &branch) } else { Value::Null };
    let mut out = json!({
        "repo": true, "root": slash(&root), "branch": branch, "changes": files.len(), "upstream": upstream,
        "changed": files.iter().take(20).map(|f| f["path"].clone()).collect::<Vec<_>>(),
        "ahead": ahead, "behind": behind, "remote": remote, "default": base, "web": web,
        "worktree": main != root, "main": slash(&main), "gh": has_gh(), "branches": branches, "pr": found,
    });
    out["quick"] = quick_action(&out);
    Ok(out)
}

/// The header's one button, after the state of the branch: what most people do next with it.
fn quick_action(s: &Value) -> Value {
    let hint = |label: &str, why: &str| json!({ "label": label, "action": null, "hint": why });
    let act = |label: &str, action: &str| json!({ "label": label, "action": action });
    let some = |key: &str| s[key].as_str().is_some_and(|v| !v.is_empty());
    let many = |key: &str| s[key].as_u64().unwrap_or(0) > 0;
    if !some("branch") {
        return hint("Commit", "Switch to a branch first (the repository is on a detached HEAD).");
    }
    let open_pr = s["pr"]["state"].as_str().is_some_and(|v| v.eq_ignore_ascii_case("open"));
    let on_default = s["branch"] == s["default"];
    if many("changes") {
        return match () {
            _ if !some("remote") || many("behind") => act("Commit", "commit"),
            _ if open_pr || on_default => act("Commit & push", "commit-push"),
            _ => act("Commit, push & PR", "commit-push-pr"),
        };
    }
    match () {
        _ if !some("remote") => hint("Commit", "Nothing to commit, and no remote to push to."),
        _ if many("behind") && many("ahead") => {
            hint("Sync", "The branch and its upstream have diverged: pull or rebase in the terminal.")
        }
        _ if many("behind") => act("Pull", "pull"),
        _ if many("ahead") && (open_pr || on_default) => act("Push", "push"),
        _ if many("ahead") => act("Push & create PR", "push-pr"),
        _ if open_pr => act("View PR", "view-pr"),
        _ if !on_default && some("upstream") => act("Create PR", "pr"),
        _ => hint("Up to date", "Nothing to commit or push."),
    }
}

fn status_rows(root: &Path) -> Res<Vec<Value>> {
    let out = git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=normal"])?;
    let mut fields = out.split('\0');
    let mut rows = Vec::new();
    while let Some(row) = fields.next() {
        let (Some(code), Some(path)) = (row.get(..2), row.get(3..)) else { continue };
        let old = if code.contains(['R', 'C']) { fields.next() } else { None };
        rows.push(json!({ "index": code[..1], "worktree": code[1..], "path": path, "from": old }));
    }
    Ok(rows)
}

pub fn list_worktrees(root: &Path) -> Res<Vec<Value>> {
    let raw = git(root, &["worktree", "list", "--porcelain"])?.replace('\r', "");
    let blocks = raw.trim().split("\n\n").map(|block| {
        let fields = block.lines().map(|l| l.split_once(' ').unwrap_or((l, "")));
        Value::Object(fields.map(|(k, v)| (k.to_string(), json!(v))).collect())
    });
    Ok(blocks.filter(|w| w["worktree"].is_string()).collect())
}

/// Everything the Git panel shows.
pub fn status(cwd: &Path) -> Res<Value> {
    let root = git_root(cwd)?;
    let branches = branches(&root);
    let log = if branches.is_empty() {
        String::new()
    } else {
        git(&root, &["log", "-30", "--format=%h%x09%an%x09%ar%x09%s"])?
    };
    let upstream = attempt(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    let (ahead, behind) = if upstream.is_empty() { (0, 0) } else { distance(&root, &upstream) };
    Ok(json!({
        "root": slash(&root), "branch": attempt(&root, &["branch", "--show-current"]), "branches": branches,
        "files": status_rows(&root)?, "log": log, "upstream": upstream, "ahead": ahead, "behind": behind,
        "worktrees": list_worktrees(&root)?, "remotes": lines(&git(&root, &["remote"])?),
        "stashes": lines(&git(&root, &["stash", "list"])?),
    }))
}

fn commit(root: &Path, message: Option<&str>) -> Res<String> {
    let message = message.map(str::trim).filter(|m| !m.is_empty());
    let message = message.ok_or_else(|| WorkbenchError::bad("Write a commit message."))?;
    git_for(root, &["commit", "-m", &message.chars().take(10_000).collect::<String>()], 120)
}

fn commit_all(root: &Path, message: Option<&str>) -> Res<String> {
    require(message.is_some_and(|m| !m.trim().is_empty()), "Write a commit message.")?;
    git(root, &["add", "--all"])?;
    commit(root, message)
}

fn push(root: &Path) -> Res<String> {
    let branch = attempt(root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "Switch to a branch before pushing.")?;
    require(!branch.starts_with('-'), "Invalid branch name.")?;
    if !attempt(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_empty() {
        return git_for(root, &["push"], 120);
    }
    let remotes = lines(&attempt(root, &["remote"]));
    let remote = remotes.iter().find(|r| *r == "origin").or(remotes.first());
    let remote = remote.ok_or_else(|| WorkbenchError::bad("Add a remote in the Git panel before pushing."))?;
    require(!remote.starts_with('-'), "Invalid remote name.")?;
    git_for(root, &["push", "--set-upstream", "--", remote, &branch], 120)
}

/// A pull request into the default branch: with the GitHub CLI when there is one, else the compare page's address.
fn create_pr(root: &Path, title: &str, body: &str) -> Res<Value> {
    let s = summary(root, false)?;
    let text = |key: &str| s[key].as_str().unwrap_or("").to_string();
    let (branch, base) = (text("branch"), text("default"));
    let into = if base.is_empty() { "the default branch" } else { &base };
    let why = format!("Create a branch for this work first: pull requests go into {into}.");
    require(!branch.is_empty() && branch != base, &why)?;
    if text("upstream").is_empty() || s["ahead"].as_u64().unwrap_or(0) > 0 {
        push(root)?;
    }
    PRS.lock().unwrap().remove(&(root.to_path_buf(), branch.clone()));
    if has_gh() {
        let mut args = vec!["pr", "create", "--head", &branch];
        if !base.is_empty() {
            args.extend(["--base", &base]);
        }
        if title.trim().is_empty() {
            args.push("--fill");
        } else {
            args.extend(["--title", title, "--body", body]);
        }
        let out = run(root, "gh", &args, 120)?;
        let url = out.split_whitespace().rev().find(|w| w.starts_with("https://")).unwrap_or("").to_string();
        return Ok(json!({ "url": url, "output": out, "created": true }));
    }
    let web = s["web"].as_str().ok_or_else(|| {
        WorkbenchError::bad("Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.")
    })?;
    // `%` first: the names only need what would end the path or the query quoted
    let quote = |s: &str| s.replace('%', "%25").replace('/', "%2F").replace('?', "%3F").replace('#', "%23");
    let base = if base.is_empty() { "main" } else { &base };
    Ok(json!({ "url": format!("{web}/compare/{}...{}?expand=1", quote(base), quote(&branch)), "created": false }))
}

/// A worktree on a new branch, in the Freehand home: its own files and index, the same history.
pub fn new_worktree(project: &Path, branch: &str, base: &str) -> Res<PathBuf> {
    let root = git_root(project)?;
    let branch = branch.trim();
    require(!branch.is_empty(), "Name the branch.")?;
    require(!branch.starts_with('-') && branch.len() <= 200, "Invalid branch name.")?;
    git(&root, &["check-ref-format", "--branch", branch])?;
    if branches(&root).iter().any(|b| b == branch) {
        let said = format!("A branch named {branch} already exists. Choose another name.");
        return Err(WorkbenchError::new(said, 409));
    }
    if !base.is_empty() {
        require(!base.starts_with('-'), "Invalid base branch.")?;
        git(&root, &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")])?;
    }
    let plain = |s: &str| -> String {
        s.chars().take(60).map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '-' }).collect()
    };
    let repo = root.file_name().map(|n| plain(&n.to_string_lossy())).unwrap_or_else(|| "repository".into());
    let parent = win::home_dir().join("worktrees").join(repo);
    std::fs::create_dir_all(&parent).map_err(|e| WorkbenchError::new(e.to_string(), 409))?;
    let target = parent.join(format!("{}-{}", plain(branch), &uuid::Uuid::new_v4().simple().to_string()[..6]));
    let path = target.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "add", "-b", branch, &path];
    if !base.is_empty() {
        args.push(base);
    }
    git_for(&root, &args, 120)?;
    Ok(real(&target))
}

/// Merges a linked worktree's branch into the branch of the main folder. A merge that conflicts is undone.
fn merge_back(root: &Path) -> Res<Value> {
    let main = main_worktree(root);
    require(main != root, "This conversation is not in a linked worktree.")?;
    let branch = attempt(root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "The worktree is not on a branch.")?;
    require(!branch.starts_with('-'), "Invalid branch name.")?;
    let clean = |dir: &Path| -> Res<bool> {
        Ok(git(dir, &["status", "--porcelain=v1", "--untracked-files=no"])?.trim().is_empty())
    };
    let refuse = |ok: bool, said: String| if ok { Ok(()) } else { Err(WorkbenchError::new(said, 409)) };
    refuse(clean(root)?, "Commit the worktree's changes first: only commits are merged.".into())?;
    let into = attempt(&main, &["branch", "--show-current"]);
    refuse(!into.is_empty(), "The main folder is not on a branch.".into())?;
    let dirty = format!("The main folder ({}) has uncommitted changes. Commit or stash them, then merge again.", slash(&main));
    refuse(clean(&main)?, dirty)?;
    match git_for(&main, &["merge", "--no-ff", "--no-edit", &branch], 120) {
        Ok(out) => Ok(json!({ "output": out, "into": into, "main": slash(&main), "branch": branch })),
        Err(e) => {
            attempt(&main, &["merge", "--abort"]);
            Err(WorkbenchError::new(
                format!("The merge into {into} conflicts, so it was undone. Merge in a terminal to resolve it.\n\n{e}"),
                409,
            ))
        }
    }
}

/// One operation of the Git panel or the header. `busy` are the folders a turn is working in now.
pub fn act(cwd: &Path, data: &Value, busy: &[PathBuf]) -> Res<Value> {
    let root = git_root(cwd)?;
    let text = |key: &str| data[key].as_str().unwrap_or("");
    let operation = text("action");
    let confirmed = |said: &str| require(data["confirm"] == true, said);
    let branch = text("branch");
    let checked_branch = || -> Res<()> {
        require(!branch.starts_with('-'), "Invalid branch.")?;
        git(&root, &["check-ref-format", "--branch", branch]).map(drop)
    };
    let mut paths = Vec::new();
    for p in data["paths"].as_array().into_iter().flatten() {
        let p = p.as_str().ok_or_else(|| WorkbenchError::bad("Invalid paths."))?;
        crate::workbench::inside(&root, p, false)?;
        paths.push(p);
    }
    let on_paths = |args: &[&str]| -> Res<String> {
        require(!paths.is_empty(), "Select at least one file.")?;
        git(&root, &[args, &["--"], &paths].concat())
    };
    let output = match operation {
        "stage" => on_paths(&["add"])?,
        "unstage" if attempt(&root, &["rev-parse", "--verify", "HEAD"]).is_empty() => on_paths(&["rm", "--cached"])?,
        "unstage" => on_paths(&["restore", "--staged"])?,
        "discard" => {
            confirmed("Confirm discarding these unstaged changes.")?;
            on_paths(&["restore", "--worktree"])?
        }
        "commit" => commit(&root, data["message"].as_str())?,
        "commit-all" => commit_all(&root, data["message"].as_str())?,
        "commit-push" => {
            confirmed("Confirm the push.")?;
            commit_all(&root, data["message"].as_str())? + &push(&root)?
        }
        "push-auto" => {
            confirmed("Confirm the push.")?;
            push(&root)?
        }
        "create-pr" => {
            confirmed("Confirm the push.")?;
            let message = data["message"].as_str().filter(|m| !m.trim().is_empty());
            let done = message.map(|m| commit_all(&root, Some(m))).transpose()?.unwrap_or_default();
            let mut out = create_pr(&root, text("title"), text("body"))?;
            out["commit"] = json!(done);
            return Ok(out);
        }
        "merge-back" => {
            confirmed("Confirm the merge.")?;
            return merge_back(&root);
        }
        "branch-delete" => {
            confirmed("Confirm deleting the merged branch.")?;
            checked_branch()?;
            git(&root, &["branch", "--delete", "--", branch])?
        }
        "fetch" | "pull" | "push" => {
            confirmed("Confirm the remote operation.")?;
            let remote = text("upstream");
            if operation == "push" && !remote.is_empty() {
                let known = lines(&git(&root, &["remote"])?).iter().any(|r| r == remote);
                require(known && !remote.starts_with('-'), "Choose a configured remote.")?;
                let current = attempt(&root, &["branch", "--show-current"]);
                require(!current.is_empty(), "Switch to a branch before setting its upstream.")?;
                require(!current.starts_with('-'), "Invalid branch name.")?;
                git_for(&root, &["push", "--set-upstream", "--", remote, &current], 120)?
            } else if operation == "pull" {
                git_for(&root, &["pull", "--ff-only"], 120)?
            } else {
                git_for(&root, &[operation], 120)?
            }
        }
        "switch" | "branch" | "merge" => {
            checked_branch()?;
            let args: &[&str] = match operation {
                "switch" => &["switch", branch],
                "branch" => &["switch", "-c", branch],
                _ => &["merge", "--no-edit", branch],
            };
            git_for(&root, args, 120)?
        }
        "worktree-add" => {
            let target = new_worktree(&root, branch, "")?;
            return Ok(json!({ "output": "", "path": target }));
        }
        "worktree-remove" => {
            confirmed("Confirm removing the clean worktree.")?;
            let target = real(Path::new(text("path")));
            let listed = list_worktrees(&root)?;
            let known = listed.iter().any(|w| real(Path::new(w["worktree"].as_str().unwrap_or(""))) == target);
            require(known, "Unknown worktree.")?;
            require(target != root, "Cannot remove the current worktree.")?;
            let used = freehand_session::session::all_sessions()
                .iter()
                .any(|s| s.cwd.as_deref().is_some_and(|c| real(Path::new(c)) == target));
            if used || busy.contains(&target) {
                let said = "Move active conversations to Trash before removing their worktree.";
                return Err(WorkbenchError::new(said, 409));
            }
            git(&root, &["worktree", "remove", "--", &target.to_string_lossy()])?
        }
        "stash" => git(&root, &["stash", "push", "-u"])?,
        "stash-pop" => git(&root, &["stash", "pop"])?,
        // shortcut: remotes cannot be added or removed here; the page only needs it once someone asks for it
        _ => return Err(WorkbenchError::bad("Unknown Git operation.")),
    };
    Ok(json!({ "output": output }))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = real(dir.path());
        git(&root, &["init", "-b", "main"]).unwrap();
        for (k, v) in [("user.name", "t"), ("user.email", "t@t"), ("commit.gpgsign", "false")] {
            git(&root, &["config", k, v]).unwrap();
        }
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        (dir, root)
    }

    #[test]
    fn summary_has_the_fields_the_header_reads_and_offers_the_next_step() {
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(summary(plain.path(), false).unwrap(), json!({ "repo": false }));

        let (_dir, root) = repo();
        let s = summary(&root, false).unwrap();
        assert_eq!((&s["repo"], &s["branch"], &s["changes"]), (&json!(true), &json!("main"), &json!(1)));
        assert_eq!((&s["changed"], &s["quick"]["action"]), (&json!(["a.txt"]), &json!("commit")));
        act(&root, &json!({ "action": "commit-all", "message": "first" }), &[]).unwrap();
        let s = summary(&root, false).unwrap();
        assert_eq!((&s["changes"], &s["quick"]["action"]), (&json!(0), &Value::Null));
        let st = status(&root).unwrap();
        assert_eq!(st["files"], json!([]));
        assert!(st["log"].as_str().unwrap().contains("first"));
        assert!(!st["root"].as_str().unwrap().contains('\\'), "the page joins and splits paths at `/`");
    }

    #[test]
    fn operations_need_their_confirmation_and_stay_in_the_repository() {
        let (_dir, root) = repo();
        for data in [
            json!({ "action": "push-auto" }),
            json!({ "action": "discard", "paths": ["a.txt"] }),
            json!({ "action": "stage", "paths": ["../outside.txt"] }),
            json!({ "action": "stage", "paths": ["C:/Windows/win.ini"] }),
            json!({ "action": "stage", "paths": [] }),
            json!({ "action": "switch", "branch": "--detach" }),
            json!({ "action": "commit", "message": " " }),
            json!({ "action": "no-such" }),
            json!({}),
        ] {
            assert!(act(&root, &data, &[]).is_err(), "accepted {data}");
        }
        act(&root, &json!({ "action": "stage", "paths": ["a.txt"] }), &[]).unwrap();
        assert_eq!(status(&root).unwrap()["files"][0]["index"], "A");
    }

    #[test]
    fn web_addresses_come_only_from_remotes_that_have_a_page() {
        for (remote, want) in [
            ("git@github.com:me/repo.git", Some("https://github.com/me/repo")),
            ("https://user@github.com/me/repo", Some("https://github.com/me/repo")),
            ("ssh://git@host.example:22/me/repo.git", Some("https://host.example/me/repo")),
            ("C:/work/repo.git", None),
            ("http://example.com/me/repo", None),
        ] {
            assert_eq!(web_url(remote).as_deref(), want, "{remote}");
        }
    }
}
