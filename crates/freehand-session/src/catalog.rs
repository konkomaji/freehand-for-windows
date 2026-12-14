//! Offline model brand icons and capability/effort catalog embedded directly in the native binary.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;

const ICONS_JSON: &str = include_str!("../../../assets/model-icons.json");
const META_JSON: &str = include_str!("../../../assets/model-metadata.json");

struct IconCatalog {
    models: HashMap<String, String>,
    families: HashMap<String, String>,
    family_of: HashMap<String, String>,
    svg: HashMap<String, String>,
}

static ICONS: OnceLock<IconCatalog> = OnceLock::new();
static METADATA: OnceLock<Value> = OnceLock::new();

fn icons() -> &'static IconCatalog {
    ICONS.get_or_init(|| {
        let v: Value = serde_json::from_str(ICONS_JSON).unwrap_or(Value::Null);
        let to_map = |key: &str| -> HashMap<String, String> {
            v.get(key)
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default()
        };
        IconCatalog {
            models: to_map("models"),
            families: to_map("families"),
            family_of: to_map("family_of"),
            svg: to_map("svg"),
        }
    })
}

pub fn metadata_root() -> &'static Value {
    METADATA.get_or_init(|| serde_json::from_str(META_JSON).unwrap_or(Value::Null))
}

fn norm(name: &str) -> String {
    let mut parts = Vec::new();
    let mut cur = String::new();
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts.join("-")
}

fn base_name(name: &str) -> String {
    let tail = name.rsplit('/').next().unwrap_or(name).split(':').next().unwrap_or("");
    let mut n = norm(tail.trim_start_matches('~'));
    for suffix in ["-latest", "-preview", "-free", "-thinking", "-exp"] {
        while let Some(stripped) = n.strip_suffix(suffix) {
            n = stripped.to_string();
        }
    }
    n
}

fn resolve_svg_slug(cat: &IconCatalog, key: &str) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    let color = format!("{key}-color");
    if cat.svg.contains_key(&color) {
        return Some(color);
    }
    if cat.svg.contains_key(key) {
        return Some(key.to_string());
    }
    None
}

pub fn brand_for(model: &str) -> Option<String> {
    let cat = icons();
    let base = base_name(model);
    let prefix = model
        .contains('/')
        .then(|| norm(model.trim_start_matches('~').split('/').next().unwrap_or("")));

    if let Some(fam) = cat.family_of.get(&base) {
        if let Some(s) = resolve_svg_slug(cat, fam) {
            return Some(s);
        }
        if let Some(maker) = cat.families.get(fam) {
            if let Some(s) = resolve_svg_slug(cat, maker) {
                return Some(s);
            }
        }
    }
    if let Some(maker) = cat.models.get(&base) {
        if let Some(s) = resolve_svg_slug(cat, maker) {
            return Some(s);
        }
    }
    if let Some(p) = prefix {
        if let Some(s) = resolve_svg_slug(cat, &p) {
            return Some(s);
        }
    }
    for key in ["claude", "openai", "anthropic", "gemini", "deepseek", "qwen", "kimi", "grok", "mistral", "meta"] {
        if base.contains(key) {
            if let Some(s) = resolve_svg_slug(cat, key) {
                return Some(s);
            }
        }
    }
    None
}

pub fn icons_for(names: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for n in names {
        if let Some(b) = brand_for(n) {
            out.insert(n.clone(), b);
        }
    }
    out
}

pub fn svg(brand: &str) -> Option<&'static [u8]> {
    icons().svg.get(brand).map(|s| s.as_bytes())
}

pub fn host_providers(api_base_or_provider: &str) -> Vec<&'static str> {
    let low = api_base_or_provider.trim().to_ascii_lowercase();
    let host = low
        .strip_prefix("https://")
        .or_else(|| low.strip_prefix("http://"))
        .unwrap_or(&low)
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    if host.contains("api.openai.com") || host.contains("chatgpt.com") || low == "openai" || low == "responses" {
        return vec!["openai"];
    }
    if host.contains("api.anthropic.com") || low == "anthropic" {
        return vec!["anthropic"];
    }
    if host.contains("generativelanguage.googleapis.com") || low == "google" || low == "gemini" {
        return vec!["google"];
    }
    if host.contains("api.x.ai") || low == "xai" {
        return vec!["xai"];
    }
    if host.contains("api.groq.com") || low == "groq" {
        return vec!["groq"];
    }
    if host.contains("api.mistral.ai") || low == "mistral" {
        return vec!["mistral"];
    }
    if host.contains("amazonaws.com") || low.starts_with("bedrock") || low == "amazon-bedrock" {
        return vec!["amazon-bedrock"];
    }
    if host.contains("openai.azure.com") || low == "azure" {
        return vec!["azure"];
    }
    if host.contains("services.ai.azure.com") || low == "azure-claude" || low == "azure-cognitive-services" {
        return vec!["azure-cognitive-services", "azure"];
    }
    if host.contains("aiplatform.googleapis.com") || low.starts_with("vertex") || low.starts_with("google-vertex") {
        return vec!["google-vertex", "google-vertex-anthropic"];
    }
    if low == "openrouter" {
        return vec!["openrouter", "openai", "anthropic", "google"];
    }
    vec![]
}

fn parse_efforts_value(val: &Value) -> Option<Vec<String>> {
    if let Some(s) = val.as_str() {
        return Some(
            s.split_whitespace()
                .filter(|t| !t.is_empty())
                .map(ToOwned::to_owned)
                .collect(),
        );
    }
    if let Some(arr) = val.as_array() {
        return Some(
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect(),
        );
    }
    None
}

fn model_candidates(model: &str) -> Vec<String> {
    let mut out = Vec::new();
    let trimmed = model.trim().trim_start_matches('~');
    if trimmed.is_empty() {
        return out;
    }
    out.push(trimmed.to_string());
    let no_at = trimmed.split('@').next().unwrap_or(trimmed);
    if no_at != trimmed {
        out.push(no_at.to_string());
    }
    let slash_tail = no_at.rsplit('/').next().unwrap_or(no_at);
    if slash_tail != no_at {
        out.push(slash_tail.to_string());
    }
    for prefix in ["global.", "us.", "eu."] {
        if let Some(stripped) = slash_tail.strip_prefix(prefix) {
            out.push(stripped.to_string());
            if let Some(after_vendor) = stripped.split_once('.').map(|(_, r)| r) {
                out.push(after_vendor.to_string());
            }
        }
    }
    if let Some((_, after_vendor)) = slash_tail.split_once('.') {
        out.push(after_vendor.to_string());
    }
    out.push(format!("{slash_tail}@default"));
    // Deduplicate while preserving lookup priority
    let mut dedup = Vec::new();
    for c in out {
        if !c.is_empty() && !dedup.contains(&c) {
            dedup.push(c);
        }
    }
    dedup
}

#[derive(Debug, Clone, Default)]
pub struct ModelCapabilities {
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub reasoning: Option<bool>,
    pub supports_images: Option<bool>,
}

/// Looks up bundled metadata (`models` table in `model-metadata.json`) for a model id.
pub fn bundled_metadata(model: &str) -> Option<ModelCapabilities> {
    let models = metadata_root().get("models")?.as_object()?;
    for cand in model_candidates(model) {
        if let Some(entry) = models.get(&cand).and_then(Value::as_object) {
            let supports_images = entry
                .get("input_modalities")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().any(|v| v.as_str() == Some("image")));
            return Some(ModelCapabilities {
                context_window: entry.get("context_window").and_then(Value::as_u64),
                max_output_tokens: entry.get("max_output_tokens").and_then(Value::as_u64),
                reasoning: entry.get("reasoning").and_then(Value::as_bool),
                supports_images,
            });
        }
    }
    None
}

/// Resolves supported reasoning effort levels for `(provider_or_api_base, model)`.
/// Checks synced `$FREEHAND_HOME/models.json` first, then embedded `model-metadata.json`.
pub fn efforts_for(provider_or_api_base: &str, model: &str) -> Vec<String> {
    let candidates = model_candidates(model);
    let providers = host_providers(provider_or_api_base);

    // 1) Optional synced models.json cache under FREEHAND_HOME
    let cache_path = freehand_core::win::home_dir().join("models.json");
    if let Ok(raw) = std::fs::read_to_string(cache_path) {
        if let Ok(cached) = serde_json::from_str::<Value>(&raw) {
            if let Some(eff_root) = cached.get("efforts") {
                for p in &providers {
                    for cand in &candidates {
                        if let Some(parsed) = eff_root.get(*p).and_then(|m| m.get(cand)).and_then(parse_efforts_value) {
                            return parsed;
                        }
                    }
                }
            }
        }
    }

    // 2) Bundled model-metadata.json
    let meta = metadata_root();
    if let Some(eff_root) = meta.get("efforts") {
        for p in &providers {
            for cand in &candidates {
                if let Some(parsed) = eff_root.get(*p).and_then(|m| m.get(cand)).and_then(parse_efforts_value) {
                    return parsed;
                }
            }
        }
        // Fallback: if caller passed raw provider name like `openai` or `anthropic` directly
        for cand in &candidates {
            if let Some(parsed) = eff_root
                .get(provider_or_api_base)
                .and_then(|m| m.get(cand))
                .and_then(parse_efforts_value)
            {
                return parsed;
            }
        }
    }

    // 3) Fallback if model is explicitly marked non-reasoning in bundled catalog
    if let Some(caps) = bundled_metadata(model) {
        if caps.reasoning == Some(false) {
            return Vec::new();
        }
    }

    vec![
        "low".into(),
        "medium".into(),
        "high".into(),
        "xhigh".into(),
        "max".into(),
    ]
}

/// Adjusts `current` effort so it matches one of the allowed efforts for `(provider_or_api_base, model)`.
pub fn fit_effort(provider_or_api_base: &str, model: &str, current: &str) -> String {
    let allowed = efforts_for(provider_or_api_base, model);
    if allowed.is_empty() {
        return current.to_string();
    }
    if allowed.iter().any(|e| e.eq_ignore_ascii_case(current)) {
        return current.to_ascii_lowercase();
    }
    for pref in ["medium", "high", "low", "xhigh", "max"] {
        if allowed.iter().any(|e| e == pref) {
            return pref.to_string();
        }
    }
    allowed[0].clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_resolves_icons_and_efforts() {
        let claude = brand_for("claude-opus-5-5").unwrap();
        assert!(svg(&claude).is_some());
        let gpt = brand_for("gpt-6-astra").unwrap();
        assert!(svg(&gpt).is_some());

        let gpt_eff = efforts_for("https://api.openai.com/v1", "gpt-6-astra");
        assert!(gpt_eff.contains(&"high".to_string()));
        assert!(gpt_eff.contains(&"xhigh".to_string()));

        let anth_eff = efforts_for("https://api.anthropic.com", "claude-opus-5-5");
        assert!(anth_eff.contains(&"max".to_string()));

        let flash_eff = efforts_for("https://generativelanguage.googleapis.com/v1beta/openai", "gemini-2.5-flash");
        assert_eq!(flash_eff, vec!["none".to_string(), "high".to_string()]);
        assert_eq!(
            fit_effort("https://generativelanguage.googleapis.com/v1beta/openai", "gemini-2.5-flash", "medium"),
            "high"
        );
    }
}
