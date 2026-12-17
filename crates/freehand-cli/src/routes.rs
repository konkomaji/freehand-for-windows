//! Which service a model choice belongs to, and what of that choice becomes the default for new sessions.

use serde_json::{json, Value};

use freehand_core::agent::AgentConfig;
use freehand_session::session::{self, ServicePreset};

/// The short list in `/model`: the service, its model, and what to say about it.
pub const BUILTIN_MODELS: &[(&str, &str, &str)] = &[
    ("openai", "gpt-6-astra", "OpenAI Responses · default flagship"),
    ("openai", "gpt-6.1-sol", "OpenAI Responses · balanced 500k"),
    ("anthropic", "claude-opus-5-5", "Anthropic Messages · 1M"),
    ("anthropic", "claude-sonnet-5-5", "Anthropic Messages · fast 1M"),
    ("gemini", "gemini-4-neon", "Google Gemini · 1M"),
    ("deepseek", "deepseek-v4-pro", "DeepSeek · reasoning 1M"),
    ("xai", "grok-4.7", "xAI · 500k"),
];

/// Where a model is reached and what signs its requests.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub model: String,
    pub provider: String,
    pub api_base: String,
    pub api_key_env: Option<String>,
    pub auth: String,
}

pub enum Choice {
    Go(Route),
    /// The service's address needs a region, resource or project first.
    NeedsPlace(&'static ServicePreset),
}

fn same_base(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Whether `cfg` already uses `preset`, whatever region or project its address names.
fn uses(cfg: &AgentConfig, preset: &ServicePreset) -> bool {
    if cfg.provider != preset.provider {
        return false;
    }
    match (preset.api_base.split_once('{'), preset.api_base.split_once('}')) {
        (Some((head, _)), Some((_, tail))) => cfg.api_base.starts_with(head) && cfg.api_base.ends_with(tail),
        _ => same_base(&cfg.api_base, preset.api_base),
    }
}

impl Route {
    /// The session's own service with another model; a gateway says where each model family lives.
    pub fn stay(cfg: &AgentConfig, model: &str) -> Self {
        let mut route = Route {
            model: model.to_string(),
            provider: cfg.provider.clone(),
            api_base: cfg.api_base.clone(),
            api_key_env: cfg.api_key_env.clone(),
            auth: cfg.auth.clone(),
        };
        if let Some((provider, base, key)) = cfg.gateway.as_ref().and_then(|gw| session::gateway_route(model, gw)) {
            route.provider = provider;
            route.api_base = base;
            route.api_key_env = key.or(route.api_key_env);
        }
        route
    }

    /// A service signed in to with a key (or Google credentials), at `api_base`.
    pub fn signed_in(preset: &ServicePreset, api_base: String) -> Self {
        Route {
            model: preset.default_model.to_string(),
            provider: preset.provider.to_string(),
            api_base,
            api_key_env: (!preset.api_key_env.is_empty()).then(|| preset.api_key_env.to_string()),
            auth: preset.auth_mode.to_string(),
        }
    }

    /// After the ChatGPT sign-in: OpenAI, with the session's model when it is one of OpenAI's already.
    pub fn chatgpt(cfg: &AgentConfig) -> Self {
        let openai = session::find_service("openai").expect("a built-in service");
        let mut route = Self::signed_in(openai, openai.api_base.to_string());
        route.auth = "auto".into();
        if uses(cfg, openai) {
            route.model = cfg.model.clone();
        }
        route
    }

    /// Writes the route into a config, as the agent does when it switches.
    pub fn apply(&self, cfg: &mut AgentConfig) {
        cfg.model = self.model.clone();
        cfg.provider = self.provider.clone();
        cfg.api_base = self.api_base.clone();
        cfg.api_key_env = self.api_key_env.clone();
        cfg.auth = self.auth.clone();
    }
}

fn at_service(preset: &'static ServicePreset, model: &str, cfg: &AgentConfig) -> Choice {
    if uses(cfg, preset) {
        return Choice::Go(Route { model: model.to_string(), ..Route::stay(cfg, model) });
    }
    if preset.api_base.contains('{') {
        return Choice::NeedsPlace(preset);
    }
    let mut route = Route::signed_in(preset, preset.api_base.to_string());
    route.model = model.to_string();
    if preset.id == "openai" {
        route.auth = "auto".into(); // a ChatGPT sign-in or the key, whichever there is
    }
    Choice::Go(route)
}

/// A row of the `/model` list: `service|model`, or `|model` for the session's own service.
pub fn picked(value: &str, cfg: &AgentConfig) -> Choice {
    let (service, model) = value.split_once('|').unwrap_or(("", value));
    match session::find_service(service) {
        Some(preset) if cfg.gateway.is_none() => at_service(preset, model, cfg),
        _ => Choice::Go(Route::stay(cfg, model)),
    }
}

/// What `/model NAME` means. A built-in model's name leaves one of the known services for the one that has it; an
/// address of the person's own (a local server, a proxy) keeps every name.
pub fn typed(name: &str, cfg: &AgentConfig) -> Choice {
    if let Some(preset) = session::find_service(name) {
        return at_service(preset, preset.default_model, cfg);
    }
    let current = session::services().iter().find(|s| uses(cfg, s));
    let built_in = BUILTIN_MODELS.iter().find(|(_, model, _)| *model == name);
    if let (Some(now), Some((service, _, _)), None) = (current, built_in, &cfg.gateway) {
        if now.id != *service && now.default_model != name {
            if let Some(preset) = session::find_service(service) {
                return at_service(preset, name, cfg);
            }
        }
    }
    Choice::Go(Route::stay(cfg, name))
}

/// Whether new sessions use the same service as `cfg`. A choice made in an older session that does not must not
/// change the default.
fn is_default_service(cfg: &AgentConfig) -> bool {
    let default = session::new_config(None, true);
    default.provider == cfg.provider && same_base(&default.api_base, &cfg.api_base) && default.gateway == cfg.gateway
}

/// Makes `route` what new sessions use. Going from one service to another saves the whole route; a change of model
/// inside one saves the model, and only if that service is the default. Returns a warning for the person, if any.
pub fn save_default(before: &AgentConfig, route: &Route, new_service: bool) -> Result<Option<String>, String> {
    if !new_service {
        if is_default_service(before) {
            session::save_setting("model", json!(route.model))?;
        }
        return Ok(None);
    }
    let mut settings = session::read_settings()?;
    for (key, value) in [
        ("provider", json!(route.provider)),
        ("api_base", json!(route.api_base)),
        ("api_key_env", json!(route.api_key_env)),
        ("auth", json!(route.auth)),
        ("model", json!(route.model)),
    ] {
        settings.insert(key.into(), value);
    }
    settings.remove("active_connection"); // the profile itself stays under `connections`
    let gateway = settings.get("gateway").is_some_and(|g| !g.is_null());
    session::write_settings(&settings)?;
    Ok(gateway.then(|| {
        "config.json still names a gateway, and new sessions use that. Remove \"gateway\" to use this service.".into()
    }))
}

pub fn save_effort(cfg: &AgentConfig, effort: &str) -> Result<(), String> {
    if is_default_service(cfg) {
        session::save_setting("reasoning_effort", Value::from(effort))?;
    }
    Ok(())
}

pub fn changes_service(cfg: &AgentConfig, route: &Route) -> bool {
    cfg.gateway.is_none() && (cfg.provider != route.provider || !same_base(&cfg.api_base, &route.api_base))
}


#[cfg(test)]
mod tests {
    use super::*;
    use freehand_core::providers;

    fn at(service: &str) -> AgentConfig {
        let preset = session::find_service(service).unwrap();
        let mut cfg = AgentConfig::default();
        Route::signed_in(preset, preset.api_base.to_string()).apply(&mut cfg);
        cfg
    }

    fn go(choice: Choice) -> Route {
        match choice {
            Choice::Go(route) => route,
            Choice::NeedsPlace(p) => panic!("{} asks for a place", p.id),
        }
    }

    #[test]
    fn a_built_in_model_never_keeps_another_services_address_or_key() {
        for from in ["openai", "anthropic", "openrouter", "xai"] {
            for (service, model, _) in BUILTIN_MODELS {
                let preset = session::find_service(service).unwrap();
                for route in [go(picked(&format!("{service}|{model}"), &at(from))), go(typed(model, &at(from)))] {
                    assert_eq!(route.model, *model);
                    assert_eq!(route.api_base, preset.api_base, "{from} -> {model}");
                    assert_eq!(route.provider, preset.provider);
                    assert_eq!(route.api_key_env.as_deref(), Some(preset.api_key_env));
                }
            }
        }
        assert_eq!(go(picked("openai|gpt-6-astra", &at("xai"))).auth, "auto");
        assert_eq!(go(picked("openai|gpt-6.1-sol", &at("openai"))).auth, "api_key");
    }

    #[test]
    fn a_service_of_ones_own_and_a_gateway_keep_their_address() {
        let mut local = AgentConfig { api_base: "http://127.0.0.1:4000/v1".into(), ..Default::default() };
        local.api_key_env = Some("LOCAL_KEY".into());
        let route = go(typed("claude-opus-5-5", &local));
        assert_eq!((route.api_base.as_str(), route.api_key_env.as_deref()), ("http://127.0.0.1:4000/v1", Some("LOCAL_KEY")));
        assert_eq!(go(picked("|anything", &local)).api_base, "http://127.0.0.1:4000/v1");

        let mut gateway = local;
        gateway.gateway = Some(json!({"api_base": "https://gw/v1", "anthropic_api_base": "https://gw/a"}));
        let route = go(picked("anthropic|claude-opus-5-5", &gateway));
        assert_eq!((route.api_base.as_str(), route.provider.as_str()), ("https://gw/a", providers::ANTHROPIC));
    }

    #[test]
    fn an_address_with_a_blank_in_it_is_asked_for_once() {
        assert!(matches!(typed("bedrock", &at("openai")), Choice::NeedsPlace(p) if p.id == "bedrock"));
        let mut there = at("bedrock");
        there.api_base = there.api_base.replace("{region}", "eu-west-1");
        assert_eq!(go(typed("bedrock", &there)).api_base, there.api_base);
        // Azure's deployment may have a built-in model's name: it stays on Azure.
        let mut azure = at("azure-claude");
        azure.api_base = azure.api_base.replace("{resource}", "mine");
        assert_eq!(go(typed("claude-opus-5-5", &azure)).api_base, azure.api_base);
    }

    #[test]
    fn choices_become_the_default_only_for_the_default_service() {
        let _home = crate::tui::test_home();
        std::fs::remove_file(session::settings_path()).ok();
        let start = session::new_config(None, true);
        let deepseek = go(picked("deepseek|deepseek-v4-pro", &start));
        assert!(changes_service(&start, &deepseek));
        assert_eq!(save_default(&start, &deepseek, true), Ok(None));
        let now = session::new_config(None, true);
        assert_eq!((now.model.as_str(), now.api_base.as_str()), ("deepseek-v4-pro", deepseek.api_base.as_str()));
        assert_eq!(now.api_key_env.as_deref(), Some("DEEPSEEK_API_KEY"));
        assert_eq!(now.auth, "api_key");

        // An older session on OpenAI: its model and effort are its own.
        save_default(&start, &go(typed("gpt-6.1-sol", &start)), false).unwrap();
        save_effort(&start, "low").unwrap();
        assert_eq!(session::new_config(None, true).model, "deepseek-v4-pro");
        save_default(&now, &go(typed("deepseek-next", &now)), false).unwrap();
        save_effort(&now, "low").unwrap();
        let now = session::new_config(None, true);
        assert_eq!((now.model.as_str(), now.reasoning_effort.as_str()), ("deepseek-next", "low"));
    }
}
