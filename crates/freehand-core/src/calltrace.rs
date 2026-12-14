//! Content-addressed API call tracing (`blobs.jsonl` + `requests.jsonl`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Returns the trace directory inside a session folder (`<session>/log/trace`).
pub fn trace_dir(session_dir: &Path) -> PathBuf {
    session_dir.join("log").join("trace")
}

/// Computes canonical SHA-256 hex digest of a JSON value.
pub fn blob_hash(value: &Value) -> String {
    let encoded = serde_json::to_vec(value).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&encoded);
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceRecord {
    pub seq: usize,
    pub ts: f64,
    pub turn: u64,
    pub kind: String,
    pub model: String,
    pub provider: String,
    pub request_blob: Option<String>,
    pub response: Option<Value>,
    pub error: Option<String>,
    pub duration_s: f64,
}

/// Content-addressed API trace logger storing deduplicated request/system blobs and per-call rows.
pub struct Trace {
    pub dir: PathBuf,
    blobs_path: PathBuf,
    requests_path: PathBuf,
    seen_blobs: HashSet<String>,
    next_seq: usize,
}

impl Trace {
    pub fn open(session_dir: &Path) -> io::Result<Self> {
        let dir = trace_dir(session_dir);
        fs::create_dir_all(&dir)?;
        let blobs_path = dir.join("blobs.jsonl");
        let requests_path = dir.join("requests.jsonl");
        let mut seen_blobs = HashSet::new();
        if blobs_path.is_file() {
            if let Ok(file) = File::open(&blobs_path) {
                for line in BufReader::new(file).lines().map_while(Result::ok) {
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        if let Some(h) = v.get("hash").and_then(Value::as_str) {
                            seen_blobs.insert(h.to_string());
                        }
                    }
                }
            }
        }
        let next_seq = if requests_path.is_file() {
            File::open(&requests_path)
                .map(|f| BufReader::new(f).lines().count())
                .unwrap_or(0)
        } else {
            0
        };
        Ok(Self {
            dir,
            blobs_path,
            requests_path,
            seen_blobs,
            next_seq,
        })
    }

    pub fn put_blob(&mut self, value: &Value) -> io::Result<String> {
        let h = blob_hash(value);
        if self.seen_blobs.insert(h.clone()) {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.blobs_path)?;
            let row = json!({ "hash": h, "value": value });
            writeln!(f, "{row}")?;
        }
        Ok(h)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_call(
        &mut self,
        ts: f64,
        turn: u64,
        kind: &str,
        model: &str,
        provider: &str,
        request_payload: Option<&Value>,
        response: Option<&Value>,
        error: Option<&str>,
        duration_s: f64,
    ) -> io::Result<usize> {
        let request_blob = match request_payload {
            Some(p) => Some(self.put_blob(p)?),
            None => None,
        };
        self.next_seq += 1;
        let rec = TraceRecord {
            seq: self.next_seq,
            ts,
            turn,
            kind: kind.to_string(),
            model: model.to_string(),
            provider: provider.to_string(),
            request_blob,
            response: response.cloned(),
            error: error.map(ToOwned::to_owned),
            duration_s,
        };
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.requests_path)?;
        writeln!(
            f,
            "{}",
            serde_json::to_string(&rec).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        )?;
        Ok(self.next_seq)
    }
}

/// Reads recorded requests and resolves blob hashes back into JSON payloads.
pub struct Reader {
    blobs: HashMap<String, Value>,
    pub requests: Vec<TraceRecord>,
}

impl Reader {
    pub fn open(session_dir: &Path) -> io::Result<Self> {
        let dir = trace_dir(session_dir);
        let mut blobs = HashMap::new();
        let blobs_path = dir.join("blobs.jsonl");
        if blobs_path.is_file() {
            for line in BufReader::new(File::open(blobs_path)?).lines().map_while(Result::ok) {
                if let Ok(mut v) = serde_json::from_str::<Value>(&line) {
                    if let (Some(h), Some(val)) = (
                        v.get("hash").and_then(Value::as_str).map(ToOwned::to_owned),
                        v.get_mut("value").map(Value::take),
                    ) {
                        blobs.insert(h, val);
                    }
                }
            }
        }
        let mut requests = Vec::new();
        let req_path = dir.join("requests.jsonl");
        if req_path.is_file() {
            for line in BufReader::new(File::open(req_path)?).lines().map_while(Result::ok) {
                if let Ok(rec) = serde_json::from_str::<TraceRecord>(&line) {
                    requests.push(rec);
                }
            }
        }
        Ok(Self { blobs, requests })
    }

    pub fn resolve_request(&self, rec: &TraceRecord) -> Option<&Value> {
        rec.request_blob.as_deref().and_then(|h| self.blobs.get(h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn trace_deduplicates_blobs_and_reads_back() {
        let dir = tempdir().unwrap();
        let mut t = Trace::open(dir.path()).unwrap();
        let req = json!({ "model": "gpt-6-astra", "input": [] });
        t.record_call(1.0, 1, "turn", "gpt-6-astra", "openai-responses", Some(&req), None, None, 0.2)
            .unwrap();
        t.record_call(2.0, 2, "turn", "gpt-6-astra", "openai-responses", Some(&req), None, Some("ok"), 0.3)
            .unwrap();

        let blobs_lines = fs::read_to_string(dir.path().join("log/trace/blobs.jsonl")).unwrap();
        assert_eq!(blobs_lines.lines().count(), 1);
        let reader = Reader::open(dir.path()).unwrap();
        assert_eq!(reader.requests.len(), 2);
        assert_eq!(reader.resolve_request(&reader.requests[0]).unwrap()["model"], "gpt-6-astra");
    }
}
