pub mod rewrites;
pub mod registry;
use crate::protocol::Api;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub enum Target {
    #[serde(rename = "legacy")]
    Legacy,
    #[serde(rename = "router-contract")]
    Router,
    #[serde(rename = "dynamo-contract")]
    Dynamo,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VideoInput {
    #[default]
    Off,
    Native,
    Frames,
}

/// Source limits after Base64 decoding and before conversion.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaLimits {
    pub max_images: usize,
    pub max_videos: usize,
    pub image_mib: usize,
    pub video_mib: usize,
    pub total_mib: usize,
    pub body_mib: usize,
}

impl MediaLimits {
    pub fn validate(self) -> Result<(), String> {
        if !(1..=600).contains(&self.max_images) || self.max_videos > 1
            || !(1..=128).contains(&self.image_mib) || !(1..=150).contains(&self.video_mib)
            || !(1..=150).contains(&self.total_mib) || !(1..=256).contains(&self.body_mib)
        {
            return Err("media_limits exceed supported bounds".into());
        }
        Ok(())
    }
}

/// An explicitly configured endpoint is an allowlist. Omitted endpoints keep
/// their existing backend contract, including native inline video on K31 Chat.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaInputs {
    #[serde(skip)]
    pub limits: Option<MediaLimits>,
    pub image_inline: bool,
    pub image_url: bool,
    pub video_inline: VideoInput,
    pub video_url: VideoInput,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Binding {
    /// Spread requests over independent Router pools using the Shim request ID.
    #[serde(default)]
    pub route_by_request: bool,
    /// Exact upstream origin -> opt-in prefill admission. Omit for legacy behavior.
    #[serde(default)]
    pub prefill_admission: std::collections::BTreeMap<String, prefill::Policy>,
    pub model_contract: Option<crate::models::Model>,
    #[serde(default)]
    pub parameter_policy: rewrites::ParameterPolicy,
    /// Applied only to generation requests that omitted the field, before model policy.
    pub default_temperature: Option<f64>,
    pub sampling_canary: Option<crate::backends::sampling::SamplingCanary>,
    pub target: Target,
    pub id: Option<String>,
    pub profile: String,
    pub version: String,
    pub namespace: String,
    pub endpoints: Vec<String>,
    pub media_owner: Option<String>,
    pub image_output: Option<crate::image_policy::ImageOutput>,
    #[serde(default)]
    pub media_inputs: std::collections::BTreeMap<String, MediaInputs>,
    #[serde(default)]
    pub router_media_disabled: bool,
    pub responses_history: Option<String>,
    pub history_store: Option<String>,
    /// Require the legacy edge's signed caller identity in addition to the binding scope.
    /// Opt-in preserves response IDs issued by existing fixed-tenant deployments.
    #[serde(default)]
    pub history_require_identity: bool,
    #[serde(default)]
    pub measured_usage: bool,
    #[serde(default)]
    pub kimi_stream_include_usage: bool,
    #[serde(default)]
    pub dynamo_chat_video: bool,
    pub timeout_seconds: Option<f64>,
    pub session_affinity_header: Option<String>,
    /// Use the authenticated caller's original Dynamo prefix partition instead of the shared one.
    #[serde(default)]
    pub isolate_prefix_cache_per_caller: bool,
    /// DeepSeek performance profile: turn reasoning off when the caller did not select it.
    #[serde(default)]
    pub default_thinking_off: bool,
    /// Match documented DeepSeek compatibility no-ops; no hosted runtime is implied.
    #[serde(default)]
    pub deepseek_stateless_compat: bool,
    /// DS4.1 only: allow text responses when every declared hosted tool is optional and unavailable.
    #[serde(default)]
    pub responses_optional_hosted_text: bool,
    pub upstream_api_key_env: Option<String>,
    pub responses_tools_compat: Option<bool>,
    /// Set false to bypass optional public protocol shims on this binding.
    pub protocol_compat: Option<bool>,
    /// Expose explicit client controls in public response objects after backend policy.
    pub responses_echo_controls: Option<bool>,
    /// Backend returns reasoning_text and consumes it as inline Responses history.
    pub responses_encrypted_reasoning: Option<bool>,
    /// The Responses frontend rejects a wire limit even for client-only functions.
    pub responses_rejects_max_tool_calls: Option<bool>,
    /// The Responses frontend validates search history and resolves discovered functions.
    pub responses_search_history: Option<bool>,
    pub model_family: Option<String>,
    /// Explicit deployment capability; model policy may impose a tighter limit.
    pub max_stop_sequences: Option<usize>,
    #[serde(default)]
    pub responses_effort_in_template: bool,
}

pub mod prefill;

impl Binding {
    pub fn route_key<'a>(&self, session: Option<&'a str>, request_id: &'a str) -> &'a str {
        if self.route_by_request { request_id } else { session.unwrap_or("") }
    }

    pub fn protocol_compat(&self) -> bool {
        self.protocol_compat.unwrap_or(true)
    }

    pub fn history_owner(&self, model: &str) -> &str {
        self.responses_history
            .as_deref()
            .unwrap_or(if self.contract(model).kimi() {
                "stateless"
            } else {
                "backend"
            })
    }
    pub fn media_owner(&self) -> &str {
        self.media_owner
            .as_deref()
            .unwrap_or(if self.target == Target::Legacy {
                "backend"
            } else {
                "worker"
            })
    }
    pub fn validate(&self, model: &str) -> Result<(), String> {
        use crate::models::kimi_k3_chat;
        if let Some(c)=&self.model_contract { c.validate(self)?; }
        self.parameter_policy.validate(model, self)?;
        if let Some(out) = &self.image_output {
            if self.media_owner() == "backend" || self.media_inputs.is_empty() || self.media_inputs.values().any(|p| p.limits.is_none()) {
                return Err(format!("{model}: image_output requires managed media_inputs and media_limits"));
            }
            let profile = crate::media::inline_profile(self.contract(model)).ok_or("missing image profile")?;
            out.validate(profile).map_err(|e| format!("{model}: {e}"))?;
        }
        if let Some(t) = self.default_temperature
            && (!(0.0..=2.0).contains(&t) || self.sampling_canary.is_some())
        {
            return Err(format!(
                "default_temperature for {model} requires 0..=2 and no sampling_canary"
            ));
        }
        if let Some(policy) = &self.sampling_canary {
            policy.validate(model, self)?;
        }
        let responses = self.endpoints.iter().any(|e| e == "responses");
        let dynamo = self.target == Target::Dynamo;
        let tools = self.responses_tools_compat.unwrap_or(true);
        if self.deepseek_stateless_compat
            && !(dynamo
                && self.protocol_compat()
                && self.family(model)
                    == crate::models::Family::DeepSeek)
        {
            return Err(
                "deepseek_stateless_compat requires a DeepSeek Dynamo protocol binding".into(),
            );
        }
        if self.responses_optional_hosted_text
            && !(crate::backends::prepare::ds41_dynamo_options(model, self)
                && self.protocol_compat()
                && tools
                && responses)
        {
            return Err(
                "optional hosted text requires the reviewed DS4.1 Dynamo Responses binding".into(),
            );
        }
        if self.isolate_prefix_cache_per_caller && !dynamo {
            return Err("isolate_prefix_cache_per_caller requires dynamo-contract".into());
        }
        if self.profile == kimi_k3_chat::PROFILE
            && !(kimi_k3_chat::selected(model, self)
                && self.endpoints == ["chat/completions"]
                && self.media_owner() == "backend")
        {
            return Err(
                "standalone K3 Chat profile requires its own native generic Chat-only binding"
                    .into(),
            );
        }
        if self.responses_encrypted_reasoning == Some(true) && !responses {
            return Err("encrypted reasoning requires Responses".into());
        }
        if self.responses_echo_controls == Some(true) && !responses {
            return Err("control echo requires Responses".into());
        }
        if self.responses_rejects_max_tool_calls == Some(true) && (!dynamo || !responses) {
            return Err("max_tool_calls workaround requires Dynamo Responses".into());
        }
        if self.responses_search_history == Some(true) && (!dynamo || !responses || !tools) {
            return Err("search history requires Dynamo Responses tool compatibility".into());
        }
        if self.max_stop_sequences == Some(0) {
            return Err("max_stop_sequences must be positive".into());
        }
        if self.responses_effort_in_template
            && !(self.target == Target::Legacy && self.contract(model).glm())
        {
            return Err("template-only Responses effort requires a native GLM binding".into());
        }
        for (name, value) in [
            ("profile", &self.profile),
            ("version", &self.version),
            ("namespace", &self.namespace),
        ] {
            if value.trim().is_empty() {
                return Err(format!("{model}: empty {name}"));
            }
        }
        if self.id.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err("empty binding ID".into());
        }
        if self.endpoints.is_empty()
            || self.endpoints.iter().any(|s| {
                Api::from_endpoint(s).is_none()
                    || (self.target == Target::Dynamo && s == "messages/count_tokens")
            })
        {
            return Err("unsupported endpoints".into());
        }
        if self.target != Target::Legacy
            && self.contract(model).kimi()
            && self.profile != "official-first-v1"
        {
            return Err("K31 requires official-first-v1".into());
        }
        if !matches!(self.media_owner(), "backend" | "worker" | "remote-images-worker")
            || (self.target != Target::Legacy && self.media_owner() != "worker")
        {
            return Err("contract bindings require Shim-owned media".into());
        }
        for (endpoint, inputs) in &self.media_inputs {
            if !self.endpoints.contains(endpoint) || endpoint == "messages/count_tokens"
                || self.media_owner() == "backend"
                || !self.contract(model).media_worker()
            {
                return Err(format!("{model}: unsupported media_inputs endpoint {endpoint}"));
            }
            if [inputs.video_inline, inputs.video_url].contains(&VideoInput::Native)
                && !(self.contract(model).kimi() && endpoint == "chat/completions" && self.target == Target::Router)
            {
                return Err(format!("{model}: native video requires K31 Router Chat"));
            }
        }
        if self.media_owner() == "worker"
            && (self.target == Target::Legacy
                || self.target == Target::Router && !self.router_media_disabled)
        {
            return Err("Router media conversion must be disabled".into());
        }
        if !matches!(self.history_owner(model), "backend" | "shim" | "stateless") {
            return Err("unknown history owner".into());
        }
        if self.history_require_identity && self.history_owner(model) != "shim" {
            return Err("history identity requires Shim-owned history".into());
        }
        if self.history_store.as_deref().is_some_and(|v| v != "shared") {
            return Err("Rust core requires shared persistent history".into());
        }
        if self.target == Target::Dynamo
            && (!self.measured_usage
                || self.endpoints.iter().any(|e| e == "responses")
                    && self.history_owner(model) != "shim")
        {
            return Err("Dynamo requires measured usage and Shim-owned Responses history".into());
        }
        if self.target != Target::Dynamo && self.measured_usage {
            return Err("measured usage is a Dynamo setting".into());
        }
        if self.dynamo_chat_video
            && (self.target != Target::Dynamo
                || !self.endpoints.iter().any(|e| e == "chat/completions"))
        {
            return Err("video capability requires Dynamo Chat".into());
        }
        if self
            .timeout_seconds
            .is_some_and(|v| !v.is_finite() || v <= 0. || v > 86400.)
        {
            return Err("invalid deadline".into());
        }
        if let Some(header) = &self.session_affinity_header
            && (self.target != Target::Dynamo
                || !matches!(
                    header.to_ascii_lowercase().as_str(),
                    "x-session-id" | "thread-id" | "x-claude-code-session-id"
                ))
        {
            return Err("invalid public session affinity header".into());
        }
        if self
            .model_family
            .as_deref()
            .is_some_and(|v| !matches!(v, "deepseek" | "kimi" | "generic"))
        {
            return Err("unknown model family".into());
        }
        Ok(())
    }
}

/// Optional operator approval of additional literal backend origins for this rules snapshot.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HotBackendOrigins {
    pub generation: u64,
    pub models: std::collections::BTreeMap<String, Vec<String>>,
}

/// Operator-published name with a separate destination and an existing backend contract.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelForward {
    pub upstream_model: String,
    pub origin: String,
}

/// Operator-owned Shieldstral endpoint. No address comes from the request.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModerationRoute {
    pub origin: String,
    pub model: String,
    #[serde(default)]
    pub aliases: Vec<String>,
}

impl ModerationRoute {
    fn validate(&self) -> Result<(), String> {
        let addr: std::net::SocketAddrV4 = self.origin.strip_prefix("http://")
            .ok_or("moderation requires an internal HTTP origin")?
            .parse().map_err(|_| "moderation requires a literal IPv4 and port")?;
        if addr.port() == 0 || !(addr.ip().is_private() || addr.ip().is_loopback())
            || self.origin != format!("http://{addr}") {
            return Err("invalid moderation origin".into());
        }
        let mut names = HashSet::new();
        if self.aliases.len() > 32 || std::iter::once(&self.model).chain(&self.aliases).any(|name| {
            name.is_empty() || name.len() > 256 || !names.insert(name)
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_/:".contains(&b))
        }) {
            return Err("invalid or duplicate moderation model name".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Rules {
    pub media_limits: Option<MediaLimits>,
    #[serde(default)]
    pub moderation_routes: std::collections::BTreeMap<String, ModerationRoute>,
    #[serde(default)]
    pub model_alias: Map<String, Value>,
    #[serde(default)]
    pub model_forwarding: std::collections::BTreeMap<String, ModelForward>,
    #[serde(default)]
    pub model_routes: Map<String, Value>,
    #[serde(default)]
    pub backend_bindings: std::collections::BTreeMap<String, Binding>,
    #[serde(default)]
    pub canonical_models: Vec<String>,
    pub default_route: Option<String>,
    #[serde(default)]
    pub responses_prompt_registry: crate::protocol::prompt_registry::Registry,
    pub hot_backend_origins: Option<HotBackendOrigins>,
    #[serde(flatten)]
    pub legacy: Map<String, Value>,
}

impl Rules {
    pub fn install_media_limits(&mut self) -> Result<(), String> {
        if let Some(limits) = self.media_limits {
            limits.validate()?;
            for (name, binding) in &mut self.backend_bindings {
                if !binding.contract(name).media_worker() { continue; }
                for endpoint in &binding.endpoints {
                    if endpoint == "messages/count_tokens" { continue; }
                    let policy = binding.media_inputs.get_mut(endpoint)
                        .ok_or_else(|| format!("{name}: media_limits require explicit media_inputs for {endpoint}"))?;
                    policy.limits = Some(limits);
                }
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for (model, binding) in &self.backend_bindings {
            if !seen.insert(model.to_lowercase()) {
                return Err("duplicate model differing only by case".into());
            }
            binding.validate(model)?;
            if binding.profile == crate::models::kimi_k3_chat::PROFILE
                && self.model_alias.iter().any(|(from, to)| {
                    let to = to.as_str().unwrap_or_default();
                    from.eq_ignore_ascii_case(model) != to.eq_ignore_ascii_case(model)
                })
            {
                return Err("standalone K3 Chat binding cannot alias another model".into());
            }
            let route = self
                .model_routes
                .get(model)
                .ok_or("contract binding requires explicit route")?;
            let urls: Vec<_> = match route {
                Value::String(s) => vec![s.as_str()],
                Value::Array(v) => v
                    .iter()
                    .map(|s| s.as_str().ok_or("non-string upstream"))
                    .collect::<Result<_, _>>()?,
                _ => return Err("invalid upstream route".into()),
            };
            if urls.is_empty() {
                return Err("empty upstream pool".into());
            }
            if binding.route_by_request && (binding.target != Target::Router
                || urls.iter().collect::<HashSet<_>>().len() != urls.len())
            {
                return Err("route_by_request requires distinct router-contract origins".into());
            }
            for (origin, policy) in &binding.prefill_admission {
                if !urls.contains(&origin.as_str()) {
                    return Err(format!("prefill_admission origin is not a route for {model}"));
                }
                policy.validate()?;
            }
            for url in urls {
                let parsed = url::Url::parse(url).map_err(|_| "invalid upstream URL")?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host_str().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                {
                    return Err("invalid upstream URL".into());
                }
            }
        }
        for (grant, route) in &self.moderation_routes {
            let model = self.model_forwarding.get(grant).map_or(grant, |f| &f.upstream_model);
            if !self.backend_bindings.get(model).is_some_and(|b| b.endpoints.iter().any(|e| e == "chat/completions")) {
                return Err("moderation requires a registered Chat binding or forwarding name".into());
            }
            route.validate()?;
        }
        if self.model_forwarding.len() > 1024 {
            return Err("too many model forwarding entries".into());
        }
        for (name, entry) in &self.model_forwarding {
            if name.is_empty() || name.len() > 256
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-/".contains(&c))
                || !seen.insert(name.to_ascii_lowercase())
                || self.model_routes.keys().chain(self.model_alias.keys()).any(|old| old.eq_ignore_ascii_case(name))
                || self.model_alias.values().filter_map(Value::as_str).any(|old| old.eq_ignore_ascii_case(name)) {
                return Err("invalid or conflicting public forwarding name".into());
            }
            let binding = self.backend_bindings.get(&entry.upstream_model).ok_or("forwarding requires a registered upstream model")?;
            if binding.profile == crate::models::kimi_k3_chat::PROFILE {
                return Err("standalone K3 Chat binding cannot be aliased".into());
            }
            let origin = entry.origin.strip_suffix('/').unwrap_or(&entry.origin);
            let (scheme, host) = origin.split_once("://").ok_or("expected a forwarding origin")?;
            let address: std::net::SocketAddr = host.parse().map_err(|_| "forwarding requires a literal IP and port without a path")?;
            if !matches!(scheme, "http" | "https") || address.port() == 0 || host.contains('%')
                || address.ip().is_multicast() || address.ip().is_unspecified() {
                return Err("invalid forwarding origin".into());
            }
        }
        if self.model_alias.values().any(|v| !v.is_string()) {
            return Err("model alias target must be a string".into());
        }
        Ok(())
    }

    pub fn forwarding(&self, name: &str) -> Option<(&str, &ModelForward)> {
        self.model_forwarding.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(k,v)|(k.as_str(),v))
    }

    pub fn resolve(&self, input: &str) -> String {
        let name = self
            .model_alias
            .iter()
            .find(|(k, _)| k.to_lowercase() == input.to_lowercase())
            .and_then(|(_, v)| v.as_str())
            .unwrap_or(input);
        self.backend_bindings
            .keys()
            .chain(self.model_routes.keys())
            .chain(self.canonical_models.iter())
            .find(|k| k.to_lowercase() == name.to_lowercase())
            .map_or_else(|| name.to_owned(), Clone::clone)
    }

    pub fn route<'a>(&'a self, model: &str, session: &str, fallback: &'a str) -> &'a str {
        let fallback = self.default_route.as_deref().unwrap_or(fallback);
        match self
            .model_routes
            .iter()
            .find(|(k, _)| k.to_lowercase() == model.to_lowercase())
            .map(|(_, v)| v)
        {
            Some(Value::String(url)) => url,
            Some(Value::Array(urls)) => urls
                .iter()
                .filter_map(Value::as_str)
                .max_by_key(|url| Md5::digest(format!("{session}|{url}")))
                .unwrap_or(fallback),
            _ => fallback,
        }
    }
}
