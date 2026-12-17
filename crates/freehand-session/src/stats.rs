//! Token and cost usage aggregator (`freehand stats`), including `--by-model` & local Codex/Claude rollups.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelStats {
    pub harness: String,
    pub model: String,
    pub sessions: usize,
    pub model_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsSummary {
    pub days: u64,
    pub sessions: usize,
    pub model_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    #[serde(default)]
    pub by_model: Vec<ModelStats>,
}

fn collect_jsonl_files(root: &Path, prefix: Option<&str>, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_jsonl_files(&p, prefix, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            let name = entry.file_name().to_string_lossy().into_owned();
            if prefix.is_none_or(|pre| name.starts_with(pre)) {
                out.push(p);
            }
        }
    }
}

fn add_model_bucket(map: &mut BTreeMap<(String, String), ModelStats>, row: ModelStats) {
    let key = (row.harness.clone(), row.model.clone());
    let entry = map.entry(key).or_insert_with(|| ModelStats {
        harness: row.harness,
        model: row.model,
        ..Default::default()
    });
    entry.sessions += 1;
    entry.model_calls += row.model_calls;
    entry.input_tokens += row.input_tokens;
    entry.cached_tokens += row.cached_tokens;
    entry.output_tokens += row.output_tokens;
    entry.cost_usd += row.cost_usd;
}

pub fn compute_stats(days: u64) -> StatsSummary {
    compute_stats_with_external(days, true)
}

pub fn compute_stats_with_external(days: u64, include_external: bool) -> StatsSummary {
    let cutoff = freehand_core::auth::now_epoch() - (days as f64) * 86400.0;
    let mut sum = StatsSummary {
        days,
        ..Default::default()
    };
    let mut buckets: BTreeMap<(String, String), ModelStats> = BTreeMap::new();

    for s in session::all_sessions() {
        if s.updated_at < cutoff {
            continue;
        }
        sum.sessions += 1;
        sum.model_calls += s.model_calls;
        sum.input_tokens += s.input_tokens;
        sum.cached_tokens += s.cached_tokens;
        sum.output_tokens += s.output_tokens;
        sum.cost_usd += s.cost_usd;
        add_model_bucket(
            &mut buckets,
            ModelStats {
                harness: "freehand".into(),
                model: s.model,
                sessions: 1,
                model_calls: s.model_calls,
                input_tokens: s.input_tokens,
                cached_tokens: s.cached_tokens,
                output_tokens: s.output_tokens,
                cost_usd: s.cost_usd,
            },
        );
    }

    if include_external {
        if let Some(home) = dirs::home_dir() {
            // Codex CLI sessions (~/.codex/sessions/**/rollout-*.jsonl)
            let codex_root = home.join(".codex").join("sessions");
            if codex_root.is_dir() {
                let mut files = Vec::new();
                collect_jsonl_files(&codex_root, Some("rollout-"), &mut files);
                for f in files {
                    let mtime = fs::metadata(&f)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    if mtime < cutoff {
                        continue;
                    }
                    let Ok(file) = File::open(&f) else { continue };
                    let mut model = String::from("codex");
                    let (mut calls, mut inp, mut cached, mut out_t) = (0u64, 0u64, 0u64, 0u64);
                    for line in BufReader::new(file).lines().map_while(Result::ok) {
                        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                        if let Some(m) = v.pointer("/payload/model").and_then(Value::as_str) {
                            model = m.to_string();
                        }
                        if v.get("type").and_then(Value::as_str) == Some("event_msg")
                            && v.pointer("/payload/type").and_then(Value::as_str) == Some("token_count")
                        {
                            if let Some(info) = v.pointer("/payload/info/last_token_usage") {
                                calls += 1;
                                inp += info.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                                cached += info.get("cached_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                                out_t += info.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                            }
                        }
                    }
                    if calls > 0 {
                        let (c, _) = freehand_core::agent::cost_for_tokens(&model, inp, cached, out_t);
                        sum.sessions += 1;
                        sum.model_calls += calls;
                        sum.input_tokens += inp;
                        sum.cached_tokens += cached;
                        sum.output_tokens += out_t;
                        sum.cost_usd += c;
                        add_model_bucket(
                            &mut buckets,
                            ModelStats {
                                harness: "codex".into(),
                                model,
                                sessions: 1,
                                model_calls: calls,
                                input_tokens: inp,
                                cached_tokens: cached,
                                output_tokens: out_t,
                                cost_usd: c,
                            },
                        );
                    }
                }
            }

            // Claude Code sessions (~/.claude/projects/*/*.jsonl)
            let claude_root = home.join(".claude").join("projects");
            if claude_root.is_dir() {
                let mut files = Vec::new();
                collect_jsonl_files(&claude_root, None, &mut files);
                for f in files {
                    let mtime = fs::metadata(&f)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    if mtime < cutoff {
                        continue;
                    }
                    let Ok(file) = File::open(&f) else { continue };
                    let mut model = String::from("claude");
                    let mut seen = std::collections::HashSet::new();
                    let (mut calls, mut inp, mut cached, mut out_t) = (0u64, 0u64, 0u64, 0u64);
                    for line in BufReader::new(file).lines().map_while(Result::ok) {
                        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                        if v.get("type").and_then(Value::as_str) == Some("assistant") {
                            if let Some(m) = v.pointer("/message/model").and_then(Value::as_str) {
                                model = m.to_string();
                            }
                            // One reply is written as several lines, each with the usage of the whole reply.
                            let key = (v.pointer("/message/id").cloned(), v.get("requestId").cloned());
                            if !seen.insert(key) {
                                continue;
                            }
                            if let Some(u) = v.pointer("/message/usage") {
                                calls += 1;
                                let fresh = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                                let cr = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                                let cc = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                                inp += fresh + cr + cc;
                                cached += cr;
                                out_t += u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                            }
                        }
                    }
                    if calls > 0 {
                        let (c, _) = freehand_core::agent::cost_for_tokens(&model, inp, cached, out_t);
                        sum.sessions += 1;
                        sum.model_calls += calls;
                        sum.input_tokens += inp;
                        sum.cached_tokens += cached;
                        sum.output_tokens += out_t;
                        sum.cost_usd += c;
                        add_model_bucket(
                            &mut buckets,
                            ModelStats {
                                harness: "claude".into(),
                                model,
                                sessions: 1,
                                model_calls: calls,
                                input_tokens: inp,
                                cached_tokens: cached,
                                output_tokens: out_t,
                                cost_usd: c,
                            },
                        );
                    }
                }
            }
        }
    }

    let mut by_model: Vec<ModelStats> = buckets.into_values().collect();
    by_model.sort_by(|a, b| b.cost_usd.total_cmp(&a.cost_usd).then(b.model_calls.cmp(&a.model_calls)));
    sum.by_model = by_model;
    sum
}
