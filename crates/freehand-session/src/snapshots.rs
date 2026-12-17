//! Per-turn Git snapshots stored privately under `~/.freehand/snapshots/`, supporting 3-way line-merge undo & rewind.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use freehand_core::win;

pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

pub const ALWAYS_LEFT_OUT: &[&str] = &[
    ".git/",
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    ".pytest_cache/",
    ".mypy_cache/",
    ".ruff_cache/",
    ".tox/",
    "target/",
    "dist/",
    "build/",
    ".next/",
    ".nuxt/",
    ".cache/",
    ".freehand/sessions/",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Restore,
    Merged(Vec<u8>),
    Kept,
    Conflict,
}

#[derive(Debug, Clone)]
pub struct PlanItem {
    pub path: String,
    pub status: String,
    pub outcome: MergeOutcome,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("{0}")]
    Failed(String),
    #[error("Files edited manually in the same places after the agent ran: {0:?}")]
    Conflict(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub commit: String,
    pub label: String,
    pub ts: f64,
    #[serde(default)]
    pub end: Option<String>,
}

pub fn store_for(workdir: &Path) -> PathBuf {
    let abs = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let key_str = abs.to_string_lossy();
    let clean = key_str.strip_prefix(r"\\?\").unwrap_or(&key_str);
    let mut h = Sha256::new();
    h.update(clean.as_bytes());
    let hash = &hex::encode(h.finalize())[..16];
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".into());
    win::home_dir().join("snapshots").join(format!("{name}-{hash}"))
}

pub type UndoOutcome = (SnapshotEntry, Vec<(String, String)>);

pub struct Snapshots {
    pub git_dir: PathBuf,
    pub index_path: PathBuf,
    pub workdir: PathBuf,
    pub disabled: Option<String>,
    lock: Mutex<()>,
    excludes_synced_at: Mutex<Option<Instant>>,
}

/// The gitignore pattern for exactly this path: anchored, with the characters that mean something escaped.
fn exclude_pattern(rel: &Path) -> String {
    let mut out = String::from("/");
    for c in rel.to_string_lossy().replace('\\', "/").chars() {
        if matches!(c, '[' | ']' | '*' | '?' | ' ') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

impl Snapshots {
    pub fn new(session_dir: &Path, workdir: &Path) -> Self {
        let own = session_dir.join("snapshots.git");
        let git_dir = if own.join("HEAD").is_file() {
            own
        } else {
            store_for(workdir)
        };
        let home_canon = dirs::home_dir().and_then(|h| fs::canonicalize(h).ok());
        let wd_canon = fs::canonicalize(workdir).ok();
        let disabled = if wd_canon.is_some() && wd_canon == home_canon {
            Some(format!("undo is off when working directly in {}", workdir.display()))
        } else {
            None
        };
        Self {
            git_dir,
            index_path: session_dir.join("snapshots.json"),
            workdir: workdir.to_path_buf(),
            disabled,
            lock: Mutex::new(()),
            excludes_synced_at: Mutex::new(None),
        }
    }

    fn clear_stale_index_lock(&self) {
        let _ = fs::remove_file(self.git_dir.join("index.lock"));
    }

    fn run_git(&self, args: &[&str], with_worktree: bool) -> Result<String, SnapshotError> {
        let mut cmd = Command::new("git");
        cmd.arg("-c")
            .arg("core.fsmonitor=false")
            .arg("-c")
            .arg("core.quotePath=false")
            .arg("-c")
            .arg("user.name=freehand")
            .arg("-c")
            .arg("user.email=freehand@localhost")
            .arg("-c")
            .arg("commit.gpgsign=false")
            .arg("--git-dir")
            .arg(&self.git_dir);
        if with_worktree {
            cmd.arg("--work-tree").arg(&self.workdir);
        }
        cmd.args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = cmd
            .output()
            .map_err(|e| SnapshotError::Failed(format!("failed to invoke git: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(SnapshotError::Failed(err.trim().to_string()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn ensure_init(&self) -> Result<(), SnapshotError> {
        if self.git_dir.join("HEAD").is_file() {
            return Ok(());
        }
        fs::create_dir_all(&self.git_dir).map_err(|e| SnapshotError::Failed(e.to_string()))?;
        self.run_git(&["init", "--bare"], false)?;
        let _ = self.run_git(&["config", "core.autocrlf", "false"], false);
        let _ = self.run_git(&["config", "core.ignorecase", "true"], false);

        // Borrow existing project repo object store via alternates so objects are never duplicated
        if let Some(root) = crate::session::git_root(&self.workdir) {
            let obj_dir = root.join(".git").join("objects");
            if obj_dir.is_dir() {
                let alt = self.git_dir.join("objects").join("info").join("alternates");
                let _ = fs::create_dir_all(alt.parent().unwrap());
                let _ = fs::write(&alt, format!("{}\n", obj_dir.display()));
            }
        }
        Ok(())
    }

    pub fn entries(&self) -> Vec<SnapshotEntry> {
        fs::read_to_string(&self.index_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_entries(&self, list: &[SnapshotEntry]) -> Result<(), SnapshotError> {
        let val = serde_json::to_value(list).map_err(|e| SnapshotError::Failed(e.to_string()))?;
        win::atomic_write_json(&self.index_path, &val)
            .map_err(|e| SnapshotError::Failed(e.to_string()))
    }

    fn sync_excludes(&self) {
        let info_dir = self.git_dir.join("info");
        let _ = fs::create_dir_all(&info_dir);
        let exclude_path = info_dir.join("exclude");
        let mut lines: Vec<String> = ALWAYS_LEFT_OUT.iter().map(|s| (*s).to_string()).collect();

        // Walk workdir shallow-safely (skipping ALWAYS_LEFT_OUT & nested .git repos) to exclude >1 MB files
        let mut stack = vec![self.workdir.clone()];
        let skip_dirs: HashSet<&str> = [
            ".git",
            "node_modules",
            ".venv",
            "venv",
            "__pycache__",
            ".pytest_cache",
            ".mypy_cache",
            ".ruff_cache",
            ".tox",
            "target",
            "dist",
            "build",
            ".next",
            ".nuxt",
            ".cache",
        ]
        .into_iter()
        .collect();
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    if skip_dirs.contains(name.as_str()) {
                        continue;
                    }
                    // Nested git repos / submodules are left out rather than failing tree indexing
                    if p != self.workdir && p.join(".git").exists() {
                        if let Ok(rel) = p.strip_prefix(&self.workdir) {
                            lines.push(format!("{}/", exclude_pattern(rel)));
                        }
                        continue;
                    }
                    stack.push(p);
                } else if ft.is_file() {
                    if let Ok(meta) = entry.metadata() {
                        if meta.len() > MAX_FILE_BYTES {
                            if let Ok(rel) = p.strip_prefix(&self.workdir) {
                                lines.push(exclude_pattern(rel));
                            }
                        }
                    }
                }
            }
        }
        let _ = fs::write(exclude_path, format!("{}\n", lines.join("\n")));
    }

    fn stage_workspace(&self) -> Result<(), SnapshotError> {
        self.clear_stale_index_lock();
        let should_scan = {
            let mut ts = self.excludes_synced_at.lock().unwrap();
            let expired = ts.is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
            if expired {
                *ts = Some(Instant::now());
            }
            expired
        };
        if should_scan {
            self.sync_excludes();
        }
        let _ = self.run_git(&["add", "-A", "--ignore-errors"], true);
        Ok(())
    }

    pub fn checkpoint(&self, label: &str) -> Result<Option<String>, SnapshotError> {
        if self.disabled.is_some() {
            return Ok(None);
        }
        let _guard = self.lock.lock().unwrap();
        let _flock = win::FileLock::acquire(&self.git_dir.join("freehand.lock"), false);
        self.ensure_init()?;
        *self.excludes_synced_at.lock().unwrap() = None;
        self.stage_workspace()?;
        let tree = self.run_git(&["write-tree"], false)?.trim().to_string();
        let mut list = self.entries();
        let parent = list.last().and_then(|e| e.end.as_deref().or(Some(e.commit.as_str())));
        let commit = if let Some(p) = parent {
            self.run_git(&["commit-tree", &tree, "-p", p, "-m", label], false)
                .or_else(|_| self.run_git(&["commit-tree", &tree, "-m", label], false))?
        } else {
            self.run_git(&["commit-tree", &tree, "-m", label], false)?
        }
        .trim()
        .to_string();
        list.push(SnapshotEntry {
            commit: commit.clone(),
            label: label.to_string(),
            ts: freehand_core::auth::now_epoch(),
            end: None,
        });
        self.save_entries(&list)?;
        Ok(Some(commit))
    }

    pub fn finish(&self, start_commit: &str) -> Result<String, SnapshotError> {
        let _guard = self.lock.lock().unwrap();
        let _flock = win::FileLock::acquire(&self.git_dir.join("freehand.lock"), false);
        self.stage_workspace()?;
        let tree = self.run_git(&["write-tree"], false)?.trim().to_string();
        let end_commit = self
            .run_git(&["commit-tree", &tree, "-p", start_commit, "-m", "turn end"], false)?
            .trim()
            .to_string();
        let mut list = self.entries();
        if let Some(entry) = list.iter_mut().rev().find(|e| e.commit == start_commit) {
            entry.end = Some(end_commit.clone());
            self.save_entries(&list)?;
        }
        Ok(end_commit)
    }

    pub fn changes_since(&self, commit: &str) -> Result<Vec<(String, String)>, SnapshotError> {
        let _guard = self.lock.lock().unwrap();
        let _flock = win::FileLock::acquire(&self.git_dir.join("freehand.lock"), false);
        self.ensure_init()?;
        self.stage_workspace()?;
        let tree_now = self.run_git(&["write-tree"], false)?.trim().to_string();
        let raw = self.run_git(&["diff-tree", "--name-status", "-r", "-z", commit, &tree_now], false)?;
        let parts: Vec<&str> = raw.split('\0').filter(|s| !s.is_empty()).collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < parts.len() {
            let st = parts[i];
            if (st.starts_with('R') || st.starts_with('C')) && i + 2 < parts.len() {
                out.push(("D".into(), parts[i + 1].to_string()));
                out.push(("A".into(), parts[i + 2].to_string()));
                i += 3;
                continue;
            }
            out.push((st[..1].to_string(), parts[i + 1].to_string()));
            i += 2;
        }
        Ok(out)
    }

    pub fn diff(&self, commit: &str, max_chars: usize) -> Result<String, SnapshotError> {
        let _guard = self.lock.lock().unwrap();
        self.stage_workspace()?;
        let tree_now = self.run_git(&["write-tree"], false)?.trim().to_string();
        let patch = self.run_git(&["diff", commit, &tree_now], false)?;
        Ok(win::truncate_middle(&patch, max_chars, None))
    }

    pub fn numstat(&self, commit: &str, to_commit: Option<&str>) -> Result<Vec<(i64, i64, String)>, SnapshotError> {
        let _guard = self.lock.lock().unwrap();
        let rhs = if let Some(to) = to_commit {
            to.to_string()
        } else {
            self.stage_workspace()?;
            self.run_git(&["write-tree"], false)?.trim().to_string()
        };
        let raw = self.run_git(&["diff-tree", "--numstat", "-r", "-z", commit, &rhs], false)?;
        let mut out = Vec::new();
        for rec in raw.split('\0').filter(|s| !s.is_empty()) {
            let mut cols = rec.splitn(3, '\t');
            let (Some(a), Some(d), Some(path)) = (cols.next(), cols.next(), cols.next()) else {
                continue;
            };
            let add = a.parse::<i64>().unwrap_or(0);
            let del = d.parse::<i64>().unwrap_or(0);
            out.push((add, del, path.to_string()));
        }
        Ok(out)
    }

    fn git_show_bytes(&self, commit: &str, rel_path: &str) -> Option<Vec<u8>> {
        let spec = format!("{commit}:{rel_path}");
        let out = Command::new("git")
            .args(["-c", "core.fsmonitor=false", "--git-dir"])
            .arg(&self.git_dir)
            .args(["show", &spec])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    }

    fn merge_three_way(&self, current: &[u8], base: &[u8], target: &[u8]) -> Result<Vec<u8>, ()> {
        let tmp_dir = self.git_dir.join("merge-tmp");
        let _ = fs::create_dir_all(&tmp_dir);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let p_cur = tmp_dir.join(format!("{id}.cur"));
        let p_base = tmp_dir.join(format!("{id}.base"));
        let p_tgt = tmp_dir.join(format!("{id}.tgt"));
        let _ = fs::write(&p_cur, current);
        let _ = fs::write(&p_base, base);
        let _ = fs::write(&p_tgt, target);
        let out = Command::new("git")
            .args(["merge-file", "-p"])
            .arg(&p_cur)
            .arg(&p_base)
            .arg(&p_tgt)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output();
        let _ = fs::remove_file(&p_cur);
        let _ = fs::remove_file(&p_base);
        let _ = fs::remove_file(&p_tgt);
        match out {
            Ok(res) if res.status.success() => Ok(res.stdout),
            _ => Err(()),
        }
    }

    /// Computes a per-file restore/3-way-merge plan before modifying the working tree.
    pub fn plan(
        &self,
        target_commit: &str,
        turn_end_commit: Option<&str>,
        force: bool,
    ) -> Result<Vec<PlanItem>, SnapshotError> {
        let changed = self.changes_since(target_commit)?;
        if changed.is_empty() {
            return Ok(Vec::new());
        }
        let _guard = self.lock.lock().unwrap();
        let _flock = win::FileLock::acquire(&self.git_dir.join("freehand.lock"), false);

        let mut post_set = HashSet::new();
        if let Some(end_c) = turn_end_commit {
            self.stage_workspace()?;
            let tree_now = self.run_git(&["write-tree"], false)?.trim().to_string();
            let post_turn = self.run_git(&["diff-tree", "--name-only", "-r", end_c, &tree_now], false)?;
            post_set = post_turn.lines().map(str::to_string).collect();
        }

        let mut plan = Vec::with_capacity(changed.len());
        for (st, rel) in changed {
            if !force && post_set.contains(&rel) {
                // Attempt 3-way line-level merge: (base=turn_end, ours=current disk, theirs=target)
                if let Some(end_c) = turn_end_commit {
                    let cur_path = self.workdir.join(&rel);
                    let cur_bytes = fs::read(&cur_path).unwrap_or_default();
                    let base_bytes = self.git_show_bytes(end_c, &rel).unwrap_or_default();
                    let tgt_bytes = self.git_show_bytes(target_commit, &rel).unwrap_or_default();
                    if cur_bytes == tgt_bytes {
                        plan.push(PlanItem {
                            path: rel,
                            status: st,
                            outcome: MergeOutcome::Kept,
                        });
                        continue;
                    }
                    if !base_bytes.is_empty() && !cur_bytes.is_empty() && !tgt_bytes.is_empty() {
                        if let Ok(merged) = self.merge_three_way(&cur_bytes, &base_bytes, &tgt_bytes) {
                            plan.push(PlanItem {
                                path: rel,
                                status: st,
                                outcome: MergeOutcome::Merged(merged),
                            });
                            continue;
                        }
                    }
                }
                plan.push(PlanItem {
                    path: rel,
                    status: st,
                    outcome: MergeOutcome::Conflict,
                });
            } else {
                plan.push(PlanItem {
                    path: rel,
                    status: st,
                    outcome: MergeOutcome::Restore,
                });
            }
        }
        Ok(plan)
    }

    /// Restores files modified by the agent back to `target_commit`, attempting 3-way merge on post-turn manual edits unless `force`.
    pub fn restore_to(
        &self,
        target_commit: &str,
        turn_end_commit: Option<&str>,
        force: bool,
    ) -> Result<Vec<(String, String)>, SnapshotError> {
        let plan = self.plan(target_commit, turn_end_commit, force)?;
        if plan.is_empty() {
            return Ok(Vec::new());
        }
        let conflicts: Vec<String> = plan
            .iter()
            .filter(|p| p.outcome == MergeOutcome::Conflict)
            .map(|p| p.path.clone())
            .collect();
        if !conflicts.is_empty() {
            return Err(SnapshotError::Conflict(conflicts));
        }

        let _guard = self.lock.lock().unwrap();
        let _flock = win::FileLock::acquire(&self.git_dir.join("freehand.lock"), false);

        let mut merged_files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut kept_files: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        for item in &plan {
            match &item.outcome {
                MergeOutcome::Merged(bytes) => merged_files.push((item.path.clone(), bytes.clone())),
                MergeOutcome::Kept => {
                    kept_files.push((item.path.clone(), fs::read(self.workdir.join(&item.path)).ok()));
                }
                _ => {}
            }
        }

        // Case-insensitive NTFS safety: apply target tree via git checkout-index -f --all & clean additions
        self.run_git(&["read-tree", target_commit], false)?;
        // With the index knowing what is on disk, only files that differ are written; the others keep their times.
        let _ = self.run_git(&["update-index", "-q", "--refresh"], true);
        self.run_git(&["checkout-index", "-a", "-f"], true)?;
        let changed: Vec<(String, String)> = plan.iter().map(|p| (p.status.clone(), p.path.clone())).collect();
        for (st, rel) in &changed {
            if st == "A" {
                let p = self.workdir.join(rel);
                if p.exists() && !changed.iter().any(|(s2, p2)| s2 != "A" && p2.eq_ignore_ascii_case(rel)) {
                    let _ = fs::remove_file(p);
                }
            }
        }
        for (rel, bytes) in merged_files {
            let p = self.workdir.join(&rel);
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = win::atomic_write(&p, &bytes);
        }
        for (rel, maybe_bytes) in kept_files {
            if let Some(bytes) = maybe_bytes {
                let _ = win::atomic_write(&self.workdir.join(&rel), &bytes);
            }
        }
        Ok(changed)
    }

    /// Restores only the specified relative paths back to `target_commit`.
    pub fn restore_paths(&self, target_commit: &str, paths: &[String]) -> Result<Vec<String>, SnapshotError> {
        let _guard = self.lock.lock().unwrap();
        let _flock = win::FileLock::acquire(&self.git_dir.join("freehand.lock"), false);
        self.ensure_init()?;
        let mut restored = Vec::new();
        for rel in paths {
            let p = self.workdir.join(rel);
            if let Some(bytes) = self.git_show_bytes(target_commit, rel) {
                if let Some(parent) = p.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if win::atomic_write(&p, &bytes).is_ok() {
                    restored.push(rel.clone());
                }
            } else if p.exists() && fs::remove_file(&p).is_ok() {
                restored.push(rel.clone());
            }
        }
        Ok(restored)
    }

    pub fn undo(&self, force: bool) -> Result<Option<UndoOutcome>, SnapshotError> {
        let mut list = self.entries();
        let Some(last) = list.pop() else {
            return Ok(None);
        };
        let restored = self.restore_to(&last.commit, last.end.as_deref(), force)?;
        self.save_entries(&list)?;
        Ok(Some((last, restored)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn checkpoint_and_undo_restores_modified_file() {
        let sess = tempdir().unwrap();
        let work = tempdir().unwrap();
        let target = work.path().join("hello.txt");
        fs::write(&target, "v1\n").unwrap();

        let snaps = Snapshots::new(sess.path(), work.path());
        snaps.checkpoint("before turn").unwrap();
        fs::write(&target, "v2\n").unwrap();

        let diff = snaps.diff(&snaps.entries()[0].commit, 10_000).unwrap();
        assert!(diff.contains("-v1"));
        assert!(diff.contains("+v2"));

        let undone = snaps.undo(false).unwrap().unwrap();
        assert!(!undone.1.is_empty());
        assert_eq!(fs::read_to_string(&target).unwrap(), "v1\n");
    }

    #[test]
    fn a_large_file_hides_only_itself_and_undo_leaves_other_files_alone() {
        let sess = tempdir().unwrap();
        let work = tempdir().unwrap();
        let at = |p: &str| work.path().join(p);
        fs::create_dir_all(at("sub")).unwrap();
        fs::write(at("data[1].bin"), vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        fs::write(at("sub/data[1].bin"), "small").unwrap();
        fs::write(at("data1.bin"), "v1").unwrap();
        fs::write(at("same.txt"), "same").unwrap();

        let snaps = Snapshots::new(sess.path(), work.path());
        snaps.checkpoint("before").unwrap();
        let before = fs::metadata(at("same.txt")).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        fs::write(at("sub/data[1].bin"), "changed").unwrap();
        fs::write(at("data1.bin"), "v2").unwrap();
        snaps.undo(true).unwrap().unwrap();
        assert_eq!(fs::read_to_string(at("sub/data[1].bin")).unwrap(), "small");
        assert_eq!(fs::read_to_string(at("data1.bin")).unwrap(), "v1");
        assert_eq!(fs::metadata(at("same.txt")).unwrap().modified().unwrap(), before);
    }

    #[test]
    fn three_way_merge_preserves_non_overlapping_manual_edits() {
        let sess = tempdir().unwrap();
        let work = tempdir().unwrap();
        let target = work.path().join("doc.txt");
        fs::write(&target, "a\nb\nc\nd\ne\n").unwrap();

        let snaps = Snapshots::new(sess.path(), work.path());
        let c0 = snaps.checkpoint("before agent").unwrap().unwrap();
        fs::write(&target, "A_AGENT\nb\nc\nd\ne\n").unwrap();
        snaps.finish(&c0).unwrap();

        // Manual post-turn edit on bottom line (non-overlapping)
        fs::write(&target, "A_AGENT\nb\nc\nd\nE_USER\n").unwrap();

        let undone = snaps.undo(false).unwrap().unwrap();
        assert!(!undone.1.is_empty());
        assert_eq!(fs::read_to_string(&target).unwrap(), "a\nb\nc\nd\nE_USER\n");
    }
}
