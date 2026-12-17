//! Journal timeline reconstruction and self-contained HTML transcript export.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use serde_json::{json, Value};

use freehand_core::agent::fmt_commas;
use freehand_core::{providers, win};

/// Keeps an image a message carried as `images/0001.png`, numbered in the order they were sent. Returns its file name.
pub fn store_image(session_dir: &Path, data: &[u8]) -> std::io::Result<String> {
    let ext = match providers::image_mime(data) {
        Some("image/png") => "png",
        Some("image/jpeg") => "jpg",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp",
        _ => "bin",
    };
    let dir = session_dir.join("images");
    fs::create_dir_all(&dir)?;
    let mut number = stored_images(session_dir).iter().filter_map(|n| n.split('.').next()?.parse::<u32>().ok()).max();
    loop {
        let next = number.unwrap_or(0) + 1;
        let name = format!("{next:04}.{ext}");
        match OpenOptions::new().write(true).create_new(true).open(dir.join(&name)) {
            Ok(mut f) => {
                f.write_all(data)?;
                return Ok(name);
            }
            // another writer may have chosen this number meanwhile
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number = Some(next),
            Err(e) => return Err(e),
        }
    }
}

/// The names in `images/`, in the order they were sent.
fn stored_images(session_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(session_dir.join("images"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub fn bash_output_text(result: &Value, max_chars: usize) -> String {
    if let Some(path) = result.get("output").and_then(Value::as_str) {
        if let Ok(bytes) = fs::read(path) {
            let raw = String::from_utf8_lossy(&bytes);
            let body = raw
                .strip_prefix("$ ")
                .and_then(|rest| rest.split_once('\n').map(|(_, b)| b))
                .unwrap_or(&raw);
            return win::truncate_middle(body, max_chars, Some(path));
        }
    }
    String::new()
}

fn journal(session_dir: &Path) -> Vec<Value> {
    let Ok(file) = File::open(session_dir.join("log").join("journal.jsonl")) else {
        return Vec::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

fn text_at<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// A message as the person wrote it: without the `<context>` Freehand puts before the first one.
pub fn user_text(text: &str) -> &str {
    match text.strip_prefix("<context>") {
        Some(rest) => rest.split_once("</context>").map_or("", |(_, said)| said),
        None => text,
    }
    .trim()
}

/// The session from its journal, oldest first: entries of kind user, shared, assistant, reasoning, bash, edit,
/// compaction, interrupt, refusal, changes and turn_end. A rewind takes back everything from the message it names.
pub fn timeline(session_dir: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut pending: Option<Value> = None;
    for ev in journal(session_dir) {
        let kind = text_at(&ev, "kind").to_string();
        if matches!(kind.as_str(), "user" | "interrupt" | "assistant" | "rewind" | "tool_call") {
            // a tool call that never got a result
            if let Some(mut call) = pending.take() {
                call["stopped"] = json!(kind == "interrupt");
                out.push(call);
            }
        }
        match kind.as_str() {
            "user" if ev["context_only"] == true => {
                out.push(json!({ "kind": "shared", "text": text_at(&ev, "text"), "ts": ev["ts"] }));
            }
            "user" => out.push(json!({
                "kind": "user",
                "text": user_text(text_at(&ev, "text")),
                "queued": ev["queued"] == true,
                "images": ev["images"].as_u64().unwrap_or(0),
                "ts": ev["ts"],
            })),
            "tool_call" => {
                let args = match &ev["args"] {
                    Value::String(raw) => serde_json::from_str(raw).unwrap_or_else(|_| json!({})),
                    other => other.clone(),
                };
                let args = if args.is_object() { args } else { json!({}) };
                pending = Some(json!({ "kind": ev["tool"], "call_id": ev["call_id"], "args": args, "ts": ev["ts"] }));
            }
            "tool_result" => {
                if let Some(mut call) = pending.take() {
                    if call["kind"] == ev["tool"] {
                        call["result"] = ev;
                    }
                    out.push(call);
                }
            }
            "transcript_edit" => {
                let mut e = ev;
                e["kind"] = json!("edit");
                e["before"] = e["items_before"].clone();
                e["after"] = e["items_after"].clone();
                out.push(e);
            }
            "compaction" => {
                let mut e = ev;
                e["estimated_after"] = e["estimated_tokens_after"].clone();
                out.push(e);
            }
            "rewind" => {
                // `users` is what the web interface writes, `user_index` what the terminal one does
                let n = ev["users"].as_u64().or_else(|| ev["user_index"].as_u64()).unwrap_or(0) as usize;
                let cut = out
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e["kind"] == "user" && e["queued"] != true)
                    .nth(n)
                    .map(|(i, _)| i);
                out.truncate(cut.unwrap_or(out.len()));
            }
            "assistant" | "reasoning" | "interrupt" | "refusal" | "changes" | "turn_end" => out.push(ev),
            _ => {}
        }
    }
    out.extend(pending);
    out
}

const OUTPUT_MAX: usize = 20_000;

/// Text cut in the middle to what an interface is sent; the whole stays in the session.
pub fn clip(text: &str) -> String {
    let len = text.chars().count();
    if len <= OUTPUT_MAX {
        return text.to_string();
    }
    let head: String = text.chars().take(OUTPUT_MAX / 2).collect();
    let tail: String = text.chars().skip(len - OUTPUT_MAX / 2).collect();
    format!("{head}\n… {} characters …\n{tail}", fmt_commas((len - OUTPUT_MAX) as u64))
}

fn kfmt(n: u64) -> String {
    match n {
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1_000.. => format!("{:.1}K", n as f64 / 1e3),
        _ => n.to_string(),
    }
}

pub fn compaction_note(tokens_before: u64, tokens_after: u64, fallback: bool, error: Option<&str>) -> String {
    if let Some(e) = error {
        return format!("Context compaction skipped: {e}");
    }
    let head = if fallback { "Context nearly full, compacted as a fallback" } else { "Context compacted" };
    format!(
        "{head}: {} → ~{} tokens; original transcript archived",
        fmt_commas(tokens_before),
        fmt_commas(tokens_after)
    )
}

/// The page's event for an edit of the transcript: by the model, by the person (`you`), or images it put there to see.
pub fn edit_event(e: &Value, you: bool) -> Value {
    if let Some(viewed) = e["viewed"].as_array().filter(|v| !v.is_empty()) {
        let sizes: Vec<String> = viewed
            .iter()
            .map(|v| match (v["w"].as_u64(), v["h"].as_u64()) {
                (Some(w), Some(h)) if w > 0 => format!("{w}×{h}"),
                _ => format!("{} KB", v["kb"].as_u64().unwrap_or(0)),
            })
            .collect();
        let more = if sizes.len() > 3 { format!(", +{}", sizes.len() - 3) } else { String::new() };
        let shown = sizes[..sizes.len().min(3)].join(", ");
        let plural = if viewed.len() == 1 { "" } else { "s" };
        let note = format!("{} image{plural} · {shown}{more}", viewed.len());
        return json!({ "type": "context_edit", "viewed": true, "note": note });
    }
    let (before, after) = (e["tokens_before"].as_u64().unwrap_or(0), e["tokens_after_est"].as_u64());
    let mut note = match after {
        Some(t1) if before > 0 => format!(
            "{} → ≈{} tokens ({:+.0}%)",
            kfmt(before),
            kfmt(t1),
            100.0 * (t1 as f64 - before as f64) / before as f64
        ),
        _ => format!("{} → {} items", e["before"].as_u64().unwrap_or(0), e["after"].as_u64().unwrap_or(0)),
    };
    let images = e["images_after"].as_i64().unwrap_or(0) - e["images_before"].as_i64().unwrap_or(0);
    if images != 0 {
        note += &format!(" · {images:+} image{}", if images.abs() == 1 { "" } else { "s" });
    }
    json!({
        "type": "context_edit", "you": you, "note": note,
        "tokens_before": e["tokens_before"], "tokens_after": e["tokens_after_est"],
    })
}

/// The session so far as the events `assets/web/app.js` shows, in the shapes of upstream's `control.history`.
pub fn web_history(session_dir: &Path) -> Vec<Value> {
    // Images are matched to messages by when those were sent: a rewound message keeps its images in the folder.
    let mut stored = stored_images(session_dir).into_iter();
    let mut pictures: Vec<(Value, Vec<String>)> = Vec::new();
    for ev in journal(session_dir) {
        let n = ev["images"].as_u64().unwrap_or(0) as usize;
        if ev["kind"] == "user" && n > 0 {
            pictures.push((ev["ts"].clone(), stored.by_ref().take(n).collect()));
        }
    }
    let mut out: Vec<Value> = Vec::new();
    let mut asked = 0usize;
    for e in timeline(session_dir) {
        let at = &e["ts"];
        match text_at(&e, "kind") {
            "user" => {
                let pics = pictures.iter().find(|(ts, _)| ts == at).map(|(_, p)| p.clone()).unwrap_or_default();
                let mut entry = json!({
                    "type": "user", "text": e["text"], "queued": e["queued"], "images": e["images"],
                    "at": at, "pictures": pics,
                });
                if e["queued"] != true {
                    entry["n"] = json!(asked); // which of the person's messages this is: what a rewind names
                    asked += 1;
                }
                out.push(entry);
            }
            "shared" => out.push(json!({ "type": "shared", "text": clip(text_at(&e, "text")) })),
            "assistant" => out.push(json!({ "type": "assistant", "text": e["text"], "at": at })),
            "reasoning" => out.push(json!({ "type": "thought", "text": e["text"], "at": at })),
            "edit" => out.push(edit_event(&e, e["when"] == "between turns")),
            "compaction" => out.push(json!({
                "type": "compaction",
                "note": compaction_note(
                    e["tokens_before"].as_u64().unwrap_or(0),
                    e["estimated_after"].as_u64().unwrap_or(0),
                    e["fallback"] == true,
                    e["error"].as_str(),
                ),
            })),
            "interrupt" => {
                if let Some(last) = out.last_mut().filter(|l| l["type"] == "assistant") {
                    last["cut"] = json!(true); // what the model was writing when it was stopped
                }
                out.push(json!({ "type": "interrupt", "at": at }));
            }
            "refusal" => out.push(json!({ "type": "turn_end", "status": "stopped_refusal", "summary": "" })),
            "turn_end" => out.push(json!({
                "type": "turn_end", "status": e["status"], "summary": text_at(&e, "summary"), "at": at,
            })),
            "changes" => out.push(json!({
                "type": "changes", "files": e["files"], "commit": e["commit"], "to": e["to"],
            })),
            name => {
                let r = e.get("result");
                let mut entry = json!({
                    "type": "tool", "name": name, "args": e["args"], "done": r.is_some(), "ok": true, "status": "",
                    "at": r.map(|r| r["ts"].clone()),
                });
                if let Some(r) = r {
                    let took = format!("{:.1}s", r["duration_s"].as_f64().unwrap_or(0.0));
                    let killed = r["killed"] == true;
                    let ok = r["exit_code"] == 0 && !killed;
                    // the output file starts with the command, of which bash_output_text takes off the first line
                    let output = bash_output_text(r, 0);
                    let rest = text_at(&e["args"], "command").split_once('\n').map(|(_, rest)| format!("{rest}\n"));
                    let output = rest.and_then(|rest| output.strip_prefix(&rest)).unwrap_or(&output);
                    entry["output"] = json!(clip(output.trim_end_matches(['\n', '\r'])));
                    entry["ok"] = json!(ok);
                    entry["status"] = json!(match (killed, ok) {
                        (true, _) => format!("killed after {took}"),
                        (_, true) => took,
                        _ => format!("exit {} · {took}", r["exit_code"]),
                    });
                } else {
                    entry["ok"] = json!(false);
                    entry["status"] = json!(if e["stopped"] == true { "stopped" } else { "no result" });
                }
                out.push(entry);
            }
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
            "edit" => {
                blocks.push_str("<div class='note'>Transcript edited mid-session</div>\n");
            }
            "shared" => {
                let txt = html_escape(text_at(&e, "text"));
                blocks.push_str(&format!("<section class='user'><h3>User, shared output</h3><pre>{txt}</pre></section>\n"));
            }
            "interrupt" => blocks.push_str("<div class='note'>Interrupted</div>\n"),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn session(lines: &[Value]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("log/outputs")).unwrap();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(dir.path().join("log/journal.jsonl"), text).unwrap();
        dir
    }

    #[test]
    fn history_has_the_shapes_the_page_reads() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("c1.txt");
        fs::write(&out, "$ echo hi\n:\nhi\n").unwrap();
        let s = session(&[
            json!({"kind":"user","ts":1.0,"text":"<context>\nfoo\n</context>\n\nhello","images":1}),
            json!({"kind":"model_call","ts":1.5}),
            json!({"kind":"tool_call","ts":2.0,"call_id":"a","tool":"bash","args":"{\"command\":\"echo hi\\n:\"}"}),
            json!({"kind":"tool_result","ts":3.0,"tool":"bash","exit_code":0,"killed":false,"duration_s":0.3,"output":out}),
            json!({"kind":"user","ts":3.5,"text":"also","queued":true}),
            json!({"kind":"tool_call","ts":4.0,"call_id":"b","tool":"bash","args":"{\"command\":\"sleep 9\"}"}),
            json!({"kind":"interrupt","ts":5.0}),
            json!({"kind":"user","ts":6.0,"text":"again"}),
            json!({"kind":"assistant","ts":7.0,"text":"done"}),
            json!({"kind":"turn_end","ts":7.1,"status":"replied","summary":""}),
        ]);
        let png = b"\x89PNG\r\n\x1a\nrest";
        assert_eq!(store_image(s.path(), png).unwrap(), "0001.png");
        let h = web_history(s.path());
        let types: Vec<&str> = h.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["user", "tool", "user", "tool", "interrupt", "user", "assistant", "turn_end"]);
        assert_eq!(h[0]["text"], "hello");
        assert_eq!((&h[0]["n"], &h[0]["pictures"]), (&json!(0), &json!(["0001.png"])));
        // addTool in app.js reads args.command: a missing args object threw and emptied the page
        assert_eq!(h[1]["args"]["command"], "echo hi\n:");
        assert_eq!((&h[1]["output"], &h[1]["status"], &h[1]["ok"]), (&json!("hi"), &json!("0.3s"), &json!(true)));
        assert!(h[2].get("n").is_none(), "a message delivered mid-turn is not one to rewind to");
        assert_eq!((&h[3]["done"], &h[3]["status"]), (&json!(false), &json!("stopped")));
        assert_eq!(h[5]["n"], 1);
    }

    #[test]
    fn a_rewind_from_either_interface_takes_back_the_message_and_what_followed() {
        for key in ["users", "user_index"] {
            let mut rewind = json!({"kind":"rewind","ts":5.0});
            rewind[key] = json!(1);
            let s = session(&[
                json!({"kind":"user","ts":1.0,"text":"one"}),
                json!({"kind":"assistant","ts":2.0,"text":"1"}),
                json!({"kind":"user","ts":3.0,"text":"two"}),
                json!({"kind":"assistant","ts":4.0,"text":"2"}),
                rewind,
                json!({"kind":"user","ts":6.0,"text":"three"}),
            ]);
            let texts: Vec<Value> = timeline(s.path()).iter().map(|e| e["text"].clone()).collect();
            assert_eq!(texts, ["one", "1", "three"]);
        }
    }

    #[test]
    fn stored_images_are_numbered_past_the_highest() {
        let s = session(&[]);
        for want in ["0001.gif", "0002.gif"] {
            assert_eq!(store_image(s.path(), b"GIF89a....").unwrap(), want);
        }
    }
}
