//! Call trace: every request as sent and what came back, in the same two files as the original Freehand.
//!
//! `blobs.jsonl` holds each distinct item once. `requests.jsonl` holds one line per request or response; a request
//! names only the items that changed since the one before it, so a long session does not store its history again and
//! again. Nothing here is shown to the model.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Where the item list sits in a stored frame.
const HOLE: &str = "<items>";

/// The trace folder of a session: beside the session, never inside it, so that the model does not come across context
/// it removed. `<home>/sessions/<id>` uses `<home>/trace/<id>`; any other folder uses a hidden sibling.
pub fn trace_dir(session_dir: &Path) -> PathBuf {
    let name = session_dir.file_name().unwrap_or_default();
    let parent = session_dir.parent().unwrap_or(Path::new("."));
    if parent.file_name().is_some_and(|n| n == "sessions") {
        return parent.parent().unwrap_or(Path::new(".")).join("trace").join(name);
    }
    parent.join(format!(".{}.trace", name.to_string_lossy()))
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn lines(path: &Path) -> impl Iterator<Item = String> {
    File::open(path).ok().into_iter().flat_map(|f| BufReader::new(f).lines().map_while(Result::ok))
}

/// The hash and JSON text of one line of `blobs.jsonl`.
fn blob_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("{\"h\":\"")?;
    let (hash, rest) = rest.split_once("\",\"v\":")?;
    Some((hash, rest.strip_suffix('}')?))
}

pub struct Trace {
    dir: PathBuf,
    seen: HashSet<String>,
    n: u64,
    last: Vec<String>,
}

impl Trace {
    pub fn open(session_dir: &Path) -> Self {
        let dir = trace_dir(session_dir);
        let seen = lines(&dir.join("blobs.jsonl"))
            .filter_map(|l| blob_line(&l).map(|(h, _)| h.to_string()))
            .collect();
        let reader = Reader::open(session_dir);
        let (n, last) = reader.requests.last_key_value().map(|(n, r)| (*n, r.items.clone())).unwrap_or_default();
        Self { dir, seen, n, last }
    }

    fn append(&self, file: &str, line: &str) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut f = OpenOptions::new().create(true).append(true).open(self.dir.join(file))?;
        writeln!(f, "{line}")
    }

    fn put(&mut self, value: &Value) -> io::Result<String> {
        let text = value.to_string();
        let h = sha(text.as_bytes());
        if !self.seen.contains(&h) {
            self.append("blobs.jsonl", &format!("{{\"h\":\"{h}\",\"v\":{text}}}"))?;
            self.seen.insert(h.clone());
        }
        Ok(h)
    }

    fn put_all(&mut self, items: &[Value]) -> io::Result<Vec<String>> {
        items.iter().map(|it| self.put(it)).collect()
    }

    /// Records a request about to be sent. `key` names the field of `body` that holds the conversation.
    pub fn request(&mut self, body: &Value, key: &str, turn: u64, ts: f64) -> io::Result<u64> {
        let hashes = self.put_all(body[key].as_array().map(Vec::as_slice).unwrap_or_default())?;
        let keep = hashes.iter().zip(&self.last).take_while(|(a, b)| a == b).count();
        let mut frame = body.clone();
        frame[key] = json!(HOLE);
        let frame = self.put(&frame)?;
        let raw = body.to_string();
        self.n += 1;
        let rec = json!({
            "n": self.n, "kind": "request", "ts": ts, "turn": turn, "frame": frame, "key": key, "keep": keep,
            "add": hashes[keep..], "items": hashes.len(), "sha": sha(raw.as_bytes()), "bytes": raw.len(),
        });
        self.append("requests.jsonl", &rec.to_string())?;
        self.last = hashes;
        Ok(self.n)
    }

    /// Records the outcome of request `n`: its output, or the error.
    pub fn response(&mut self, n: u64, result: Result<&Value, &str>, latency_s: f64, ts: f64) -> io::Result<()> {
        let mut rec = json!({ "n": n, "kind": "response", "ts": ts, "ok": result.is_ok(), "latency_s": latency_s });
        match result {
            Ok(out) => {
                let items = out.as_array().cloned().unwrap_or_else(|| vec![out.clone()]);
                rec["output"] = json!(self.put_all(&items)?);
            }
            Err(e) => rec["error"] = json!(e),
        }
        self.append("requests.jsonl", &rec.to_string())
    }

    /// Records a context edit: the items before and after it.
    pub fn edit(&mut self, turn: u64, when: &str, old: &[Value], new: &[Value], ts: f64) -> io::Result<()> {
        let (before, after) = (self.put_all(old)?, self.put_all(new)?);
        let only = |a: &[String], b: &[String]| a.iter().filter(|h| !b.contains(h)).cloned().collect::<Vec<_>>();
        let rec = json!({
            "kind": "edit", "ts": ts, "turn": turn, "when": when,
            "removed": only(&before, &after), "added": only(&after, &before), "after": after,
        });
        self.append("requests.jsonl", &rec.to_string())
    }
}

pub struct Request {
    pub turn: u64,
    pub frame: String,
    pub key: String,
    pub items: Vec<String>,
}

/// Rebuilds what a session's model calls sent and received.
pub struct Reader {
    blobs: HashMap<String, Value>,
    corrupt: HashSet<String>,
    pub requests: BTreeMap<u64, Request>,
    pub responses: HashMap<u64, Value>,
}

impl Reader {
    pub fn open(session_dir: &Path) -> Self {
        let dir = trace_dir(session_dir);
        let mut blobs = HashMap::new();
        let mut corrupt = HashSet::new();
        for line in lines(&dir.join("blobs.jsonl")) {
            let Some((h, text)) = blob_line(&line) else { continue };
            match serde_json::from_str(text) {
                Ok(v) if sha(text.as_bytes()) == h => {
                    blobs.insert(h.to_string(), v);
                }
                _ => {
                    corrupt.insert(h.to_string());
                }
            }
        }
        let strings = |v: &Value| -> Vec<String> {
            v.as_array().into_iter().flatten().filter_map(|h| h.as_str().map(str::to_string)).collect()
        };
        let mut requests = BTreeMap::new();
        let mut responses = HashMap::new();
        let mut last: Vec<String> = Vec::new();
        for line in lines(&dir.join("requests.jsonl")) {
            // A line cut by a crash is skipped.
            let Ok(rec) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(n) = rec["n"].as_u64() else { continue };
            if rec["kind"] == "request" {
                last.truncate(rec["keep"].as_u64().unwrap_or(0) as usize);
                last.extend(strings(&rec["add"]));
                let text = |k: &str| rec[k].as_str().unwrap_or("").to_string();
                let turn = rec["turn"].as_u64().unwrap_or(0);
                requests.insert(n, Request { turn, frame: text("frame"), key: text("key"), items: last.clone() });
            } else if rec["kind"] == "response" {
                responses.insert(n, rec);
            }
        }
        Self { blobs, corrupt, requests, responses }
    }

    fn blob(&self, h: &str) -> Result<&Value, String> {
        self.blobs.get(h).ok_or_else(|| {
            format!("{} item {h}", if self.corrupt.contains(h) { "corrupt" } else { "missing" })
        })
    }

    /// Request `n` as it was sent. Fails if one of its stored parts is missing or does not match its hash.
    pub fn body(&self, n: u64) -> Result<Value, String> {
        let rec = self.requests.get(&n).ok_or_else(|| format!("no request #{n}"))?;
        let mut body = self.blob(&rec.frame)?.clone();
        let items: Result<Vec<Value>, String> = rec.items.iter().map(|h| self.blob(h).cloned()).collect();
        body[rec.key.as_str()] = Value::Array(items?);
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn trace_stores_each_item_once_and_rebuilds_requests() {
        let home = tempdir().unwrap();
        let session = home.path().join("sessions").join("s1");
        let first = json!({ "model": "m", "input": [{ "t": "one" }] });
        let second = json!({ "model": "m", "input": [{ "t": "one" }, { "t": "héllo" }] });
        let mut t = Trace::open(&session);
        let n = t.request(&first, "input", 1, 1.0).unwrap();
        t.response(n, Ok(&json!([{ "t": "out" }])), 0.2, 1.2).unwrap();
        drop(t);
        let mut t = Trace::open(&session); // a resumed session continues the numbering
        let n2 = t.request(&second, "input", 2, 2.0).unwrap();
        t.response(n2, Err("HTTP 500"), 0.1, 2.1).unwrap();

        let r = Reader::open(&session);
        assert_eq!((n, n2), (1, 2));
        assert_eq!(r.body(1).unwrap(), first);
        assert_eq!(r.body(2).unwrap(), second);
        assert_eq!(r.responses[&2]["error"], "HTTP 500");
        let blobs = home.path().join("trace").join("s1").join("blobs.jsonl");
        let text = fs::read_to_string(&blobs).unwrap();
        assert_eq!(text.matches("\"one\"").count(), 1);
        assert!(!session.exists(), "the trace must stay outside the session folder");

        fs::write(&blobs, text.replace("héllo", "changed")).unwrap();
        assert!(Reader::open(&session).body(2).unwrap_err().contains("corrupt"));
    }
}
