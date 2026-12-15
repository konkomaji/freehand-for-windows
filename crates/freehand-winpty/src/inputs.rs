//! Terminal composer helpers: workspace `@` file index, project-aware input history,
//! Windows image path extraction (`C:\...`, UNC, quoted, dragged files), and streamed `!` shell execution.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::attachments;

const INDEX_TTL: Duration = Duration::from_secs(15);
const MAX_INDEX_FILES: usize = 25_000;
const MAX_IMAGES_PER_MSG: usize = 8;

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub rel: String,
    pub lower: String,
}

pub struct FileIndex {
    cwd: PathBuf,
    entries: Vec<FileEntry>,
    loaded_at: Option<Instant>,
}

impl FileIndex {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            entries: Vec::new(),
            loaded_at: None,
        }
    }

    pub fn set_cwd(&mut self, cwd: PathBuf) {
        if self.cwd != cwd {
            self.cwd = cwd;
            self.loaded_at = None;
        }
    }

    pub fn refresh_if_stale(&mut self) {
        if let Some(t) = self.loaded_at {
            if t.elapsed() < INDEX_TTL {
                return;
            }
        }
        self.entries = scan_workspace_files(&self.cwd);
        self.loaded_at = Some(Instant::now());
    }

    pub fn search(&mut self, query: &str, limit: usize) -> Vec<String> {
        self.refresh_if_stale();
        let q = query.trim().replace('\\', "/").to_ascii_lowercase();
        if q.is_empty() {
            return self.entries.iter().take(limit).map(|e| e.rel.clone()).collect();
        }
        let mut scored: Vec<(i32, &str)> = Vec::new();
        for e in &self.entries {
            let fname = e.lower.rsplit('/').next().unwrap_or(&e.lower);
            let score = if fname == q {
                0
            } else if fname.starts_with(&q) {
                1
            } else if e.lower.starts_with(&q) {
                2
            } else if fname.contains(&q) {
                3
            } else if e.lower.contains(&q) {
                4
            } else if is_subsequence(&q, &e.lower) {
                5
            } else {
                continue;
            };
            scored.push((score, &e.rel));
        }
        scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.len().cmp(&b.1.len())).then(a.1.cmp(b.1)));
        scored.into_iter().take(limit).map(|(_, s)| s.to_string()).collect()
    }
}

fn is_subsequence(needle: &str, hay: &str) -> bool {
    let mut n = needle.chars();
    let Some(mut cur) = n.next() else {
        return true;
    };
    for ch in hay.chars() {
        if ch == cur {
            if let Some(next) = n.next() {
                cur = next;
            } else {
                return true;
            }
        }
    }
    false
}

fn scan_workspace_files(cwd: &Path) -> Vec<FileEntry> {
    if let Ok(out) = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "ls-files", "-z", "-co", "--exclude-standard"])
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            let mut list: Vec<FileEntry> = out
                .stdout
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .take(MAX_INDEX_FILES)
                .map(|s| {
                    let rel = String::from_utf8_lossy(s).replace('\\', "/");
                    let lower = rel.to_ascii_lowercase();
                    FileEntry { rel, lower }
                })
                .collect();
            list.sort_by(|a, b| a.lower.cmp(&b.lower));
            return list;
        }
    }

    // Fallback walk skipping common heavy folders
    let skip: HashSet<&str> = [
        ".git",
        "node_modules",
        "target",
        ".venv",
        "venv",
        "__pycache__",
        "dist",
        "build",
        ".next",
        ".cache",
    ]
    .into_iter()
    .collect();
    let mut out = Vec::new();
    let mut stack = vec![cwd.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if out.len() >= MAX_INDEX_FILES {
            break;
        }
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
                if !skip.contains(name.as_str()) {
                    stack.push(p);
                }
            } else if ft.is_file() {
                if let Ok(rel) = p.strip_prefix(cwd) {
                    let s = rel.to_string_lossy().replace('\\', "/");
                    let lower = s.to_ascii_lowercase();
                    out.push(FileEntry { rel: s, lower });
                    if out.len() >= MAX_INDEX_FILES {
                        break;
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| a.lower.cmp(&b.lower));
    out
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub ts: String,
    pub cwd: String,
    pub text: String,
}

/// Project-aware multiline composer history stored in `~/.freehand/history`.
pub struct ProjectHistory {
    path: PathBuf,
    cwd_key: String,
    all: Vec<HistoryEntry>,
}

impl ProjectHistory {
    pub fn load(cwd: &Path) -> Self {
        let path = freehand_core::win::home_dir().join("history");
        let cwd_key = freehand_session::session::project_key(cwd);
        let mut all = Vec::new();
        if let Ok(file) = File::open(&path) {
            let mut cur_ts = String::new();
            let mut cur_cwd = String::new();
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                if let Some(meta) = line.strip_prefix("# ") {
                    if let Some((t, c)) = meta.split_once(" · ") {
                        cur_ts = t.trim().to_string();
                        cur_cwd = c.trim().to_string();
                    } else {
                        cur_ts = meta.trim().to_string();
                        cur_cwd.clear();
                    }
                } else if !line.is_empty() {
                    let decoded = line.replace("\\n", "\n").replace("\\r", "\r").replace("\\\\", "\\");
                    all.push(HistoryEntry {
                        ts: std::mem::take(&mut cur_ts),
                        cwd: std::mem::take(&mut cur_cwd),
                        text: decoded,
                    });
                }
            }
        }
        Self { path, cwd_key, all }
    }

    /// Returns history strings ordered with current project entries first, newest first, deduplicated.
    pub fn ordered(&self) -> Vec<HistoryEntry> {
        let mut seen = HashSet::new();
        let mut local = Vec::new();
        let mut global = Vec::new();
        for e in self.all.iter().rev() {
            if !seen.insert(e.text.clone()) {
                continue;
            }
            if e.cwd.eq_ignore_ascii_case(&self.cwd_key) {
                local.push(e.clone());
            } else {
                global.push(e.clone());
            }
        }
        local.extend(global);
        local
    }

    pub fn append(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.all.last().is_some_and(|e| e.text == trimmed && e.cwd.eq_ignore_ascii_case(&self.cwd_key)) {
            return;
        }
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.all.push(HistoryEntry {
            ts,
            cwd: self.cwd_key.clone(),
            text: trimmed.to_string(),
        });
        if self.all.len() > 2000 {
            let drain = self.all.len() - 2000;
            self.all.drain(..drain);
        }
        let mut out = String::new();
        for e in &self.all {
            let enc = e.text.replace('\\', "\\\\").replace('\r', "\\r").replace('\n', "\\n");
            out.push_str(&format!("# {} · {}\n{}\n", e.ts, e.cwd, enc));
        }
        let _ = freehand_core::win::atomic_write(&self.path, out.as_bytes());
    }
}

fn is_image_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"))
        .unwrap_or(false)
}

fn resolve_candidate_image(token: &str, cwd: &Path) -> Option<PathBuf> {
    let clean = token.trim().trim_matches('"').trim_matches('\'');
    if clean.is_empty() {
        return None;
    }
    let p = PathBuf::from(clean);
    let abs = if p.is_absolute() { p } else { cwd.join(p) };
    (abs.is_file() && is_image_ext(&abs)).then_some(abs)
}

pub type NamedImage = (String, Vec<u8>);

/// Scans pasted/typed text for local or dragged-in Windows image paths, loads & normalizes up to 8 images.
/// Returns `(cleaned_text, attached_images)` alongside human-readable notices for any unreadable paths.
pub fn find_images(
    text: &str,
    cwd: &Path,
    max_image_bytes: usize,
) -> (String, Vec<NamedImage>, Vec<String>) {
    let mut images = Vec::new();
    let mut notes = Vec::new();
    let mut seen_paths = HashSet::new();

    // Parse quoted strings ("..." or '...') and whitespace tokens
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut tokens: Vec<(usize, usize, &str)> = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let q = bytes[i];
        if q == b'"' || q == b'\'' {
            let start = i;
            i += 1;
            let inner_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let inner = &text[inner_start..i];
            if i < bytes.len() {
                i += 1;
            }
            tokens.push((start, i, inner));
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            tokens.push((start, i, &text[start..i]));
        }
    }

    let mut remove_ranges = Vec::new();
    for (start, end, tok) in tokens {
        if let Some(abs) = resolve_candidate_image(tok, cwd) {
            if images.len() >= MAX_IMAGES_PER_MSG {
                notes.push(format!("Skipped {} (max {MAX_IMAGES_PER_MSG} images per message)", abs.display()));
                continue;
            }
            let canon = fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
            if !seen_paths.insert(canon.clone()) {
                remove_ranges.push((start, end));
                continue;
            }
            match fs::read(&abs) {
                Ok(raw) => match attachments::prepare(&raw, max_image_bytes) {
                    Ok(prepared) => {
                        let name = abs
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "image.png".into());
                        images.push((name, prepared));
                        remove_ranges.push((start, end));
                    }
                    Err(e) => notes.push(format!("Could not prepare {}: {e}", abs.display())),
                },
                Err(e) => notes.push(format!("Could not read {}: {e}", abs.display())),
            }
        }
    }

    if remove_ranges.is_empty() {
        return (text.to_string(), images, notes);
    }

    let mut cleaned = String::with_capacity(text.len());
    let mut cursor = 0;
    for (s, e) in remove_ranges {
        cleaned.push_str(&text[cursor..s]);
        cursor = e;
    }
    cleaned.push_str(&text[cursor..]);
    let final_txt = cleaned
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    (final_txt, images, notes)
}

/// Executes a quick local `!` shell command cleanly with real-time streamed output lines.
pub fn run_shell_streamed(
    command: &str,
    cwd: &Path,
    line_tx: mpsc::UnboundedSender<String>,
    cancel: Arc<AtomicBool>,
) -> i32 {
    let shell = freehand_core::win::resolve_shell();
    let mut cmd = if shell.is_bash {
        let mut c = Command::new(&shell.executable);
        c.args(["-lc", command]);
        c
    } else {
        let mut c = Command::new("cmd.exe");
        c.args(["/C", command]);
        c
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    let Ok(mut child) = cmd.spawn() else {
        let _ = line_tx.send("Failed to spawn shell".into());
        return 1;
    };

    let tx_out = line_tx.clone();
    let out_h = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx_out.send(l);
            }
        })
    });
    let tx_err = line_tx.clone();
    let err_h = child.stderr.take().map(|err| {
        std::thread::spawn(move || {
            for l in BufReader::new(err).lines().map_while(Result::ok) {
                let _ = tx_err.send(l);
            }
        })
    });

    loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            break;
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                if let Some(h) = out_h {
                    let _ = h.join();
                }
                if let Some(h) = err_h {
                    let _ = h.join();
                }
                return st.code().unwrap_or(1);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => break,
        }
    }
    if let Some(h) = out_h {
        let _ = h.join();
    }
    if let Some(h) = err_h {
        let _ = h.join();
    }
    130
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_images_extracts_quoted_windows_paths() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("screen shot.png");
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut fs::File::create(&img_path).unwrap(), image::ImageFormat::Png)
            .unwrap();

        let prompt = format!("inspect this \"{}\" carefully", img_path.display());
        let (clean, imgs, notes) = find_images(&prompt, dir.path(), 4_000_000);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].0, "screen shot.png");
        assert!(clean.contains("inspect this"));
        assert!(!clean.contains("screen shot.png"));
    }

    #[test]
    fn history_prioritizes_current_project() {
        let h = ProjectHistory {
            path: PathBuf::from("nul"),
            cwd_key: "D:\\proj".into(),
            all: vec![
                HistoryEntry { ts: "1".into(), cwd: "D:\\proj".into(), text: "first".into() },
                HistoryEntry { ts: "2".into(), cwd: "C:\\other".into(), text: "other".into() },
                HistoryEntry { ts: "3".into(), cwd: "D:\\proj".into(), text: "second".into() },
            ],
        };
        let ord = h.ordered();
        assert_eq!(ord.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), vec!["second", "first", "other"]);
    }
}
