//! Journal timeline reconstruction and self-contained HTML transcript export.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::{json, Value};

use freehand_core::win;

pub fn store_image(session_dir: &Path, data: &[u8], mime: &str) -> std::io::Result<String> {
    let ext = match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    let dir = session_dir.join("images");
    fs::create_dir_all(&dir)?;
    let name = format!("{}.{ext}", uuid::Uuid::new_v4().simple());
    win::atomic_write(&dir.join(&name), data)?;
    Ok(name)
}

pub fn bash_output_text(result: &Value, max_chars: usize) -> String {
    if let Some(path) = result.get("output").and_then(Value::as_str) {
        if let Ok(raw) = fs::read_to_string(path) {
            let body = raw
                .strip_prefix("$ ")
                .and_then(|rest| rest.split_once('\n').map(|(_, b)| b))
                .unwrap_or(&raw);
            return win::truncate_middle(body, max_chars, Some(path));
        }
    }
    String::new()
}

/// Parses `log/journal.jsonl` pairing bash calls with results cleanly.
pub fn timeline(session_dir: &Path) -> Vec<Value> {
    let jpath = session_dir.join("log").join("journal.jsonl");
    let Ok(file) = File::open(&jpath) else {
        return Vec::new();
    };
    let mut entries: Vec<Value> = Vec::new();
    let mut call_index: HashMap<String, usize> = HashMap::new();

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(ev) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "bash" => {
                if let Some(cid) = ev.get("call_id").and_then(Value::as_str) {
                    call_index.insert(cid.to_string(), entries.len());
                }
                entries.push(ev);
            }
            "tool_result" => {
                let target_idx = ev
                    .get("call_id")
                    .and_then(Value::as_str)
                    .and_then(|cid| call_index.get(cid).copied())
                    .or_else(|| {
                        entries.iter().rposition(|e| {
                            e.get("kind").and_then(Value::as_str) == Some("bash") && e.get("result").is_none()
                        })
                    });
                if let Some(idx) = target_idx {
                    entries[idx]["result"] = ev;
                }
            }
            "rewind" => {
                let to_user = ev.get("user_index").and_then(Value::as_u64);
                entries.push(ev);
                if let Some(n) = to_user {
                    entries.retain(|e| {
                        e.get("kind").and_then(Value::as_str) == Some("rewind")
                            || e.get("user_n").and_then(Value::as_u64).is_none_or(|un| un < n)
                    });
                }
            }
            "turn_end" | "model_call" => {}
            _ => entries.push(ev),
        }
    }
    entries
}

/// Converts timeline entries into the frontend `history` shape used by `src/freehand/web/app.js`.
pub fn web_history(session_dir: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut user_n = 0usize;
    for e in timeline(session_dir) {
        let kind = e.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user" => {
                let text = e.get("text").and_then(Value::as_str).unwrap_or("");
                out.push(json!({
                    "type": "user",
                    "n": user_n,
                    "text": text,
                    "ts": e.get("ts"),
                }));
                user_n += 1;
            }
            "assistant" => {
                let text = e.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    out.push(json!({ "type": "say", "text": text, "ts": e.get("ts") }));
                }
            }
            "bash" => {
                let cmd = e
                    .get("args")
                    .and_then(|a| a.get("command"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let desc = e
                    .get("args")
                    .and_then(|a| a.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let res = e.get("result");
                let exit = res.and_then(|r| r.get("exit_code")).and_then(Value::as_i64);
                let out_txt = res.map(|r| bash_output_text(r, 8000)).unwrap_or_default();
                out.push(json!({
                    "type": "tool",
                    "name": "bash",
                    "command": cmd,
                    "description": desc,
                    "exit_code": exit,
                    "output": out_txt,
                    "ts": e.get("ts")
                }));
            }
            _ => {}
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Generates a standalone, CSS-styled HTML export of the session timeline.
pub fn export_html(session_dir: &Path, title: &str) -> String {
    let entries = timeline(session_dir);
    let mut blocks = String::new();
    for e in entries {
        match e.get("kind").and_then(Value::as_str).unwrap_or("") {
            "user" => {
                let txt = html_escape(e.get("text").and_then(Value::as_str).unwrap_or(""));
                blocks.push_str(&format!("<section class='user'><h3>User</h3><pre>{txt}</pre></section>\n"));
            }
            "assistant" => {
                let txt = html_escape(e.get("text").and_then(Value::as_str).unwrap_or(""));
                blocks.push_str(&format!("<section class='assistant'><h3>Assistant</h3><pre>{txt}</pre></section>\n"));
            }
            "bash" => {
                let cmd = html_escape(
                    e.get("args")
                        .and_then(|a| a.get("command"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
                let res = e
                    .get("result")
                    .map(|r| html_escape(&bash_output_text(r, 20_000)))
                    .unwrap_or_default();
                let failed = e
                    .get("result")
                    .and_then(|r| r.get("exit_code"))
                    .and_then(Value::as_i64)
                    .is_some_and(|c| c != 0);
                let cls = if failed { "bash fail" } else { "bash" };
                blocks.push_str(&format!(
                    "<details class='{cls}'><summary>$ {cmd}</summary><pre>{res}</pre></details>\n"
                ));
            }
            "compaction" => {
                let before = e.get("tokens_before").and_then(Value::as_u64).unwrap_or(0);
                let after = e.get("estimated_after").and_then(Value::as_u64).unwrap_or(0);
                blocks.push_str(&format!(
                    "<div class='note'>Compacted context: {before} -> {after} tokens</div>\n"
                ));
            }
            "edit" | "transcript_edit" => {
                blocks.push_str("<div class='note'>Transcript edited mid-session</div>\n");
            }
            "viewed_images" => {
                blocks.push_str("<div class='note'>Attached images into context</div>\n");
            }
            "rewind" => {
                blocks.push_str("<div class='note'>Rewound session state</div>\n");
            }
            _ => {}
        }
    }
    let esc_title = html_escape(title);
    format!(
        "<!doctype html><html lang='en'><head><meta charset='utf-8'><title>{esc_title}</title>\
        <style>:root{{color-scheme:dark light}}\
        body{{font-family:system-ui,-apple-system,Segoe UI,sans-serif;max-width:920px;margin:2.5rem auto;padding:0 1.25rem;background:#121316;color:#e8eaed;line-height:1.55}}\
        h1{{font-size:1.5rem;margin-bottom:1.5rem}}\
        section,details{{margin:1rem 0;padding:1rem 1.25rem;border-radius:10px;background:#1a1c22;border:1px solid #2b2f3a}}\
        section.user{{border-left:3px solid #6b9eff}}\
        section.assistant{{border-left:3px solid #7ee787}}\
        details.fail{{border-color:#d9534f}}\
        summary{{cursor:pointer;font-family:Cascadia Code,Consolas,monospace;font-size:13px;color:#9eb5d9}}\
        .note{{margin:.6rem 0;padding:.45rem .8rem;border-radius:6px;background:#20232b;color:#9da5b4;font-size:12.5px}}\
        pre{{white-space:pre-wrap;word-break:break-word;font-family:Cascadia Code,Consolas,monospace;font-size:13px;margin:.5rem 0 0}}\
        @media (prefers-color-scheme:light){{body{{background:#f8f9fa;color:#1f2328}}section,details{{background:#fff;border-color:#d0d7de}}.note{{background:#eaeef2;color:#57606a}}summary{{color:#0969da}}}}</style>\
        </head><body><h1>{esc_title}</h1>{blocks}</body></html>"
    )
}
