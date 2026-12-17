//! Terminal composer helpers: workspace `@` file index, project-aware input history,
//! Windows image path extraction (`C:\...`, UNC, quoted, dragged files), and streamed `!` shell execution.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::attachments;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// What `run_shell_streamed` returns for a command that was stopped.
pub const STOPPED: i32 = 130;
const INDEX_TTL: Duration = Duration::from_secs(15);
const MAX_INDEX_FILES: usize = 25_000;
pub const MAX_IMAGES_PER_MSG: usize = 8;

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

/// Project-aware multiline composer history stored in `~/.freehand/history`, in the format the Python version also
/// reads and writes: a `# time · folder` line, then each line of the message after a `+`.
pub struct ProjectHistory {
    path: PathBuf,
    cwd_key: String,
    all: Vec<HistoryEntry>,
}

/// Earlier versions of this port wrote a message as one line, with `\\`, `\n` and `\r` escaped.
fn unescape_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            other => {
                out.push('\\');
                out.extend(other);
            }
        }
    }
    out
}

fn parse_history(text: &str) -> Vec<HistoryEntry> {
    let mut all: Vec<HistoryEntry> = Vec::new();
    let (mut ts, mut cwd) = (String::new(), String::new());
    let mut in_message = false;
    for line in text.split('\n') {
        if let Some(part) = line.strip_prefix('+') {
            if in_message {
                let last = all.last_mut().expect("a message is open");
                last.text.push('\n');
                last.text.push_str(part);
            } else {
                all.push(HistoryEntry { ts: ts.clone(), cwd: cwd.clone(), text: part.to_string() });
                in_message = true;
            }
            continue;
        }
        in_message = false;
        if let Some(head) = line.strip_prefix("# ") {
            let (t, c) = head.split_once(" · ").unwrap_or((head, ""));
            ts = t.trim().to_string();
            cwd = c.trim().to_string();
        } else if !line.trim().is_empty() {
            let text = unescape_line(line.trim_end_matches('\r'));
            all.push(HistoryEntry { ts: ts.clone(), cwd: cwd.clone(), text });
        }
    }
    all
}

fn encode_history(entry: &HistoryEntry) -> String {
    let mut out = format!("\n# {} · {}\n", entry.ts, entry.cwd);
    for line in entry.text.split('\n') {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

impl ProjectHistory {
    pub fn load(cwd: &Path) -> Self {
        let path = freehand_core::win::home_dir().join("history");
        let raw = fs::read(&path).unwrap_or_default();
        Self {
            path,
            cwd_key: freehand_session::session::project_key(cwd),
            all: parse_history(&String::from_utf8_lossy(&raw)),
        }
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
        let entry = HistoryEntry {
            ts: chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
            cwd: self.cwd_key.clone(),
            text: trimmed.to_string(),
        };
        // Appended, never rewritten: another window may have added to the file since it was read.
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = f.write_all(encode_history(&entry).as_bytes());
        }
        self.all.push(entry);
    }
}

pub(crate) fn is_image_file(path: &Path) -> bool {
    path.is_file() && path.extension()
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
    is_image_file(&abs).then_some(abs)
}

pub type NamedImage = (String, Vec<u8>);

/// Reads an image file and fits it into `max_bytes`.
pub fn load_image(path: &Path, max_bytes: usize) -> Result<NamedImage, String> {
    let size = fs::metadata(path).map_err(|e| format!("Could not read {}: {e}", path.display()))?.len();
    if size > attachments::MAX_INPUT_BYTES as u64 {
        return Err(format!("Could not attach {}: it is over 20 MB", path.display()));
    }
    let raw = fs::read(path).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let data = attachments::prepare(&raw, max_bytes)
        .map_err(|e| format!("Could not attach {}: {e}", path.display()))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "image".into());
    Ok((name, data))
}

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
            match load_image(&abs, max_image_bytes) {
                Ok(image) => {
                    images.push(image);
                    remove_ranges.push((start, end));
                }
                Err(e) => notes.push(e),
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

/// Runs a `!` command, sending its output on line by line, until it ends or `cancel` is set.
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
    cmd.creation_flags(CREATE_NO_WINDOW);

    let Ok(mut child) = cmd.spawn() else {
        let _ = line_tx.send("Failed to spawn shell".into());
        return 1;
    };

    let readers = [
        child.stdout.take().map(|out| forward_lines(out, line_tx.clone())),
        child.stderr.take().map(|err| forward_lines(err, line_tx)),
    ];
    let mut status = None;
    loop {
        if cancel.load(Ordering::SeqCst) {
            // The shell's children too: killing only the shell leaves the command itself running. The readers are not
            // waited for, because something that outlives this may still hold the pipes.
            let _ = Command::new("taskkill")
                .args(["/T", "/F", "/PID", &child.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            let _ = child.kill();
            return STOPPED;
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(done) => status = done,
                Err(_) => return 1,
            }
        }
        if let Some(st) = status {
            if readers.iter().flatten().all(|h| h.is_finished()) {
                return st.code().unwrap_or(1);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Sends a pipe's lines on. Bytes that are not UTF-8 (a console program's own code page) are replaced, not fatal.
fn forward_lines(pipe: impl Read + Send + 'static, tx: mpsc::UnboundedSender<String>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut raw = Vec::new();
        while reader.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0) {
            let _ = tx.send(String::from_utf8_lossy(&raw).trim_end_matches(['\r', '\n']).to_string());
            raw.clear();
        }
    })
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
    fn history_round_trips_in_the_shared_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        // One entry as the Python version writes it, then two as earlier versions of this port did.
        fs::write(
            &path,
            "\n# 2026-12-01 10:00:00.123456 · D:\\proj\n+first\n+\n+third line\n\
             # 2026-12-02 10:00:00 · D:\\proj\nopen C:\\\\new\\\\raw\\nthen stop\n# 2026-12-03 · C:\\other\nplain\n",
        )
        .unwrap();
        let load = || ProjectHistory {
            path: path.clone(),
            cwd_key: "D:\\proj".into(),
            all: parse_history(&fs::read_to_string(&path).unwrap()),
        };
        let texts = |h: &ProjectHistory| h.all.iter().map(|e| e.text.clone()).collect::<Vec<_>>();
        let mut h = load();
        assert_eq!(texts(&h), ["first\n\nthird line", "open C:\\new\\raw\nthen stop", "plain"]);
        assert_eq!(h.all[2].cwd, "C:\\other");

        for text in ["cd C:\\new\\r", "a\n\n# not a heading\n+b", "héllo \\n"] {
            h.append(text);
        }
        assert_eq!(texts(&load()), texts(&h));
        assert_eq!(load().ordered()[0].text, "héllo \\n");
        assert!(fs::read_to_string(&path).unwrap().ends_with("· D:\\proj\n+héllo \\n\n"));
    }

    #[test]
    fn stopping_a_shell_command_ends_it_and_bad_bytes_do_not_end_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (stop, cwd) = (cancel.clone(), dir.path().to_path_buf());
        let run = std::thread::spawn(move || run_shell_streamed("echo one && ping -n 60 127.0.0.1", &cwd, tx, stop));
        assert_eq!(rx.blocking_recv().unwrap().trim(), "one");
        let began = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(run.join().unwrap(), STOPPED);
        assert!(began.elapsed() < Duration::from_secs(30));

        let (tx, mut rx) = mpsc::unbounded_channel();
        forward_lines(std::io::Cursor::new(b"caf\x82\r\nnext".to_vec()), tx).join().unwrap();
        assert_eq!(rx.try_recv().unwrap(), "caf\u{fffd}");
        assert_eq!(rx.try_recv().unwrap(), "next");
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
