//! Named connection profiles (`connections` in `config.json`), service metadata, and saved model lists.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::session;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
}

pub fn list_connections() -> Vec<ConnectionProfile> {
    let settings = session::load_settings();
    let Some(map) = settings.get("connections").and_then(Value::as_object) else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(id, v)| {
            let name = v.get("name").and_then(Value::as_str).unwrap_or(id).to_string();
            let models = v.get("models").cloned();
            // upstream and the web interface keep the settings under `config`, the older shape beside the name
            let obj = v.get("config").unwrap_or(v).as_object()?;
            Some(ConnectionProfile {
                id: id.clone(),
                name,
                provider: obj
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("openai-responses")
                    .to_string(),
                api_base: obj.get("api_base").and_then(Value::as_str).map(ToOwned::to_owned),
                api_key_env: obj.get("api_key_env").and_then(Value::as_str).map(ToOwned::to_owned),
                model: obj.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
                models: models.as_ref().and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.as_str().map(ToOwned::to_owned))
                        .collect()
                }),
            })
        })
        .collect()
}

pub fn saved_models(cfg: &freehand_core::agent::AgentConfig) -> Option<Vec<String>> {
    let cid = cfg.connection_id.as_deref()?;
    list_connections()
        .into_iter()
        .find(|c| c.id == cid)
        .and_then(|c| c.models)
}

pub fn activate_connection(id: &str) -> Result<Map<String, Value>, String> {
    let mut settings = session::read_settings()?;
    let conns = settings
        .get("connections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let profile = conns
        .get(id)
        .map(|p| p.get("config").unwrap_or(p))
        .and_then(Value::as_object)
        .ok_or_else(|| format!("Connection {id:?} not found"))?;
    for k in ["provider", "api_base", "api_key_env", "model", "auth", "gateway"] {
        if let Some(v) = profile.get(k) {
            settings.insert(k.to_string(), v.clone());
        } else {
            settings.remove(k);
        }
    }
    settings.insert("active_connection".into(), json!(id));
    session::write_settings(&settings)?;
    Ok(settings)
}
