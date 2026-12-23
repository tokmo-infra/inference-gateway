use crate::error::invalid;
use crate::{
    backends::opaque_id,
    config::{Binding, Target},
    error::ApiError,
    media,
    models::{self, Family},
    protocol::{Api, responses},
};
use serde_json::{Value, json};
type Result<T> = std::result::Result<T, ApiError>;

pub(crate) fn ds41_dynamo_options(model: &str, binding: &Binding) -> bool {
    binding.contract(model).ds_options(binding)
}

// DeepSeek's Messages input schema permits an absent/null signature. Dynamo
// requires a string but only consumes the thinking text. Keep opaque strings intact.
fn normalize_unsigned_thinking(body: &mut Value) -> Result<bool> {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(false);
    };
    let mut changed = false;
    for (i, message) in messages.iter_mut().enumerate() {
        if message["role"] != "assistant" {
            continue;
        }
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for (j, block) in blocks.iter_mut().enumerate() {
            if block["type"] != "thinking" {
                continue;
            }
            let invalid = |field: &str, reason: &str| {
                let path = format!("messages[{i}].content[{j}].{field}");
                ApiError::bad_request(
                    "invalid_request_schema",
                    Some(path.clone()),
                    format!("{path}: {reason}"),
                )
            };
            if !block["thinking"].is_string() {
                return Err(invalid(
                    "thinking",
                    "a thinking block requires a string here",
                ));
            }
            match &block["signature"] {
                Value::String(_) => (),
                Value::Null => {
                    block["signature"] = json!("");
                    changed = true;
                }
                _ => return Err(invalid("signature", "expected a string or null")),
            }
        }
    }
    Ok(changed)
}

fn chat_compat_options(body: &mut Value, reviewed: bool, labels: &mut Vec<String>) -> Result<()> {
    let obj = body.as_object_mut().expect("validated request object");
    if reviewed && models::deepseek_controls::chat_aliases(obj)? {
        labels.push("chat:thinking-aliases".into());
    }
    // Some clients use the bare name of a declared function. A mode or an
    // ambiguous name must never be turned into a different tool selection.
    if reviewed
        && let Some(name) = obj.get("tool_choice").and_then(Value::as_str)
        && !matches!(name, "auto" | "none" | "required" | "")
    {
        let top = obj.get("tools").and_then(Value::as_array).into_iter().flatten();
        let dynamic = obj.get("messages").and_then(Value::as_array).into_iter().flatten()
            .filter(|m| m["role"] == "system")
            .filter_map(|m| m["tools"].as_array()).flatten();
        let matches = top.filter(|t| t["type"] == "function" && t["function"]["name"] == name)
            .chain(dynamic.filter(|t| t["function"]["name"] == name || t["name"] == name))
            .take(2).count();
        if matches == 1 {
            let choice = json!({"type":"function", "function":{"name":name}});
            obj.insert("tool_choice".into(), choice);
            labels.push("tool_choice:declared-name".into());
        } else if matches > 1 {
            return Err(ApiError::bad_request("conflicting_parameters", Some("tool_choice".into()),
                "Multiple tools have this name. Use a unique function name in tools and system messages."));
        }
    }
    // The V4.1 renderer embeds any response_format as a mandatory schema.
    // Plain text is the default. Forward all other shapes for backend validation.
    if reviewed
        && obj
            .get("response_format")
            .and_then(Value::as_object)
            .is_some_and(|f| f.len() == 1 && f.get("type").and_then(Value::as_str) == Some("text"))
    {
        obj.remove("response_format");
        labels.push("response_format:text-default".into());
    }
    for (field, allowed, message) in [
        (
            "prompt_cache_retention",
            &["in_memory", "24h"][..],
            "Expected 'in_memory' or '24h'.",
        ),
        (
            "verbosity",
            &["low", "medium", "high"][..],
            "Expected 'low', 'medium', or 'high'.",
        ),
    ] {
        let Some(value) = obj.get(field) else {
            continue;
        };
        if !value.is_null() && !value.as_str().is_some_and(|v| allowed.contains(&v)) {
            return invalid(field, message);
        }
        // Only the reviewed binding treats these standard controls as hints.
        if reviewed {
            if !value.is_null() {
                labels.push(format!("{field}:ignored"));
            }
            obj.remove(field);
        }
    }
    Ok(())
}

pub fn media_wire(body: &mut Value, api: Api, dynamo: bool, chat_video: bool) -> Result<()> {
    let contract = models::Model::lookup(body["model"].as_str().unwrap_or_default());
    wire(body, api, dynamo, chat_video, contract)
}
fn wire(
    body: &mut Value,
    api: Api,
    dynamo: bool,
    chat_video: bool,
    contract: &models::Model,
) -> Result<()> {
    let kimi = contract.kimi();
    for slot in media::slots_for(body, api, contract) {
        let part = body.pointer_mut(&slot.pointer).unwrap();
        let mode = part["type"].as_str().unwrap().to_owned();
        let kind = media::kind(&mode).unwrap();
        if dynamo && kind == "video" && !(api == Api::Chat && chat_video) {
            return Err(
                ApiError::new(400, "video_not_supported", "video_not_supported").at(slot.location),
            );
        }
        if dynamo && api == Api::Chat {
            let field = media::url_field(&mode);
            if part[field].is_string() {
                part[field] = json!({"url":part[field]});
            }
        }
        if api == Api::Responses && mode == "input_image" {
            if kimi {
                models::kimi::image_detail(part, &slot.location)?;
            } else if let Some(url) = part["image_url"]
                .get("url")
                .filter(|v| v.is_string())
                .cloned()
            {
                let detail = part["image_url"].get("detail").cloned();
                part["image_url"] = url;
                if !part.as_object().unwrap().contains_key("detail")
                    && let Some(detail) = detail
                {
                    part["detail"] = detail;
                }
            }
            if dynamo
                && !part["image_url"].is_string()
                && crate::protocol::errors::truthy(&part["file_id"])
            {
                return Err(ApiError::new(
                    400,
                    "media_reference_not_supported",
                    "media_reference_not_supported",
                )
                .at(format!("{}.file_id", slot.location)));
            }
            part.as_object_mut()
                .unwrap()
                .entry("detail")
                .or_insert(json!("auto"));
        }
    }
    Ok(())
}
pub async fn request(
    body: &mut Value,
    model: &str,
    api: Api,
    binding: &Binding,
    tenant: &str,
    key: &[u8],
    media: &media::Adapter,
    history_expanded: bool,
    reservation: &mut crate::transport::budget::Reservation,
) -> Result<Vec<String>> {
    request_scoped(
        body,
        model,
        api,
        binding,
        super::BindingScope::new(tenant, key),
        media,
        history_expanded,
        reservation,
    )
    .await
}

fn apply_parameters(
    body: &mut Value,
    model: &str,
    api: Api,
    binding: &Binding,
) -> Result<Vec<String>> {
    body["model"] = json!(model);
    let mut labels = vec!["backend-contract".into()];
    let overrides = binding.parameter_policy.prepare_sampling(body, api)?;
    // Default before model normalization so model-specific constraints still win.
    if api != Api::CountTokens
        && let Some(t) = binding.default_temperature
        && body.get("temperature").is_none()
    {
        body["temperature"] = json!(t);
        labels.push("sampling:default-temperature".into());
    }
    let dynamo = binding.target == Target::Dynamo;
    if dynamo && binding.protocol_compat() {
        if binding.deepseek_stateless_compat && matches!(api, Api::Messages | Api::CountTokens) {
            models::deepseek_stateless::messages(body)?;
        }
        // Flash Messages accepts null as the default, but Dynamo requires a bool
        // when the key is present. Preserve all other values for normal validation.
        if api == Api::Messages
            && ds41_dynamo_options(model, binding)
            && let Some(obj) = body.as_object_mut()
            && obj.get("stream").is_some_and(Value::is_null)
        {
            obj.shift_remove("stream");
            labels.push("stream:null-as-omitted".into());
        }
        super::protocol_options::normalize(body, api, binding.deepseek_stateless_compat)?;
        if api == Api::Messages
            && binding.contract(model).messages_compat
            && binding.deepseek_stateless_compat
            && ds41_dynamo_options(model, binding)
            && normalize_unsigned_thinking(body)?
        {
            labels.push("thinking:empty-signature".into());
        }
    }
    if api == Api::Chat && dynamo && binding.protocol_compat() {
        chat_compat_options(body, ds41_dynamo_options(model, binding), &mut labels)?;
    }
    let glm = binding.contract(model).glm() && binding.profile == "official-first-v1";
    let family = binding.family(model);
    models::effort::apply_policy(
        body,
        binding.contract(model).glm(),
        family,
        &binding.profile,
        api,
        &binding.parameter_policy,
        &mut labels,
    )?;
    if api == Api::Responses
        && (binding.target != Target::Legacy
            || binding.contract(model).kimi()
            || binding.contract(model).glm())
    {
        responses::normalize(body)?;
        if dynamo
            && binding.protocol_compat()
            && binding.responses_rejects_max_tool_calls.unwrap_or(true)
        {
            responses::omit_builtin_tool_limit_for_client_functions(body)?;
        }
        wire(body, api, false, false, binding.contract(model))?;
    }
    if glm && api != Api::CountTokens {
        labels.extend(models::glm::apply(body, api)?);
    }
    if family == Family::DeepSeek {
        models::deepseek::normalize_reasoning_alias(body, api)?;
    }
    if api != Api::CountTokens && binding.target != Target::Legacy {
        match family {
            Family::Kimi => labels.extend(models::kimi::apply(
                body,
                api,
                Some(binding.kimi_stream_include_usage),
            )?),
            Family::DeepSeek if binding.profile == models::deepseek_controls::PROFILE => {
                labels.push(
                    models::deepseek_controls::apply_profile(
                        body,
                        api,
                        binding.default_thinking_off,
                    )?
                    .into(),
                );
            }
            Family::DeepSeek => models::deepseek::apply(body, api),
            Family::Generic => (),
        }
    }
    for rule in overrides {
        let field = rule.field;
        let prefix = format!("force_sampling:{field}=");
        labels.retain(|label| !label.starts_with(&prefix));
        if rule.changed || body.get(field) != Some(&rule.value) {
            body[field] = rule.value;
            labels.push(format!("sampling:policy:{field}"));
        }
    }
    Ok(labels)
}

fn validate_backend_controls(
    body: &mut Value,
    model: &str,
    api: Api,
    binding: &Binding,
    history_expanded: bool,
) -> Result<()> {
    if let Some(limit) = binding.max_stop_sequences {
        let key = match api {
            Api::Chat => Some("stop"),
            Api::Messages => Some("stop_sequences"),
            _ => None,
        };
        if let Some(key) = key
            && body[key]
                .as_array()
                .is_some_and(|values| values.len() > limit)
        {
            return invalid(
                key,
                format!("This backend supports at most {limit} stop strings."),
            );
        }
    }
    if api == Api::Responses {
        match binding.history_owner(model) {
            "shim" => {
                if !history_expanded
                    || body.get("previous_response_id").is_some()
                    || body.get("previous_input_messages").is_some()
                {
                    return invalid(
                        "previous_response_id",
                        "Resolve and expand authorized history before selecting this backend.",
                    );
                }
                body["store"] = json!(false);
            }
            "stateless" => {
                for key in [
                    "previous_response_id",
                    "conversation",
                    "previous_input_messages",
                ] {
                    if body.get(key).is_some_and(|v| !v.is_null()) {
                        let mut e = ApiError::invalid(
                            key,
                            "This service requires the full conversation in input.",
                        );
                        e.code = "unsupported_parameter".into();
                        return Err(e);
                    }
                    body.as_object_mut().unwrap().remove(key);
                }
                body["store"] = json!(false);
            }
            _ => (),
        }
    }
    Ok(())
}

fn dynamo_wire(body: &mut Value, api: Api, binding: &Binding, family: Family) -> Result<()> {
    if api == Api::Responses
        && binding.profile == models::deepseek_controls::PROFILE
        && body["reasoning"]["effort"] == "max"
    {
        // The pinned Responses enum lacks max, but its template extension
        // accepts it. Model policy already set the exact canonical grade.
        body["reasoning"].as_object_mut().unwrap().remove("effort");
    }
    for key in ["nvext", "cache_salt"] {
        body.as_object_mut().unwrap().remove(key);
    }
    if binding.measured_usage {
        body["nvext"] = json!({"require_measured_usage":true});
    }
    if api == Api::Messages
        && family == Family::DeepSeek
        && body["stop_sequences"]
            .as_array()
            .is_some_and(|stops| !stops.is_empty())
    {
        // Stop strings are enforced by Dynamo. Ask it for the matched string
        // so its Messages converter can distinguish it from an ordinary EOS.
        body["nvext"]["extra_fields"] = json!(["stop_reason"]);
    }
    if api == Api::Responses && family == Family::DeepSeek {
        if body["input"].is_null() && body["instructions"].as_str().is_some_and(|s| !s.is_empty()) {
            body["input"] = json!([]);
        }
        if body["reasoning"].is_null() {
            body["reasoning"] = json!({"summary":"auto"});
        } else if body["reasoning"].is_object()
            && body["reasoning"]["effort"] != "none"
            && body["reasoning"]["summary"].is_null()
        {
            body["reasoning"]["summary"] = json!("auto");
        }
    }
    // Explicit video policies are applied before Dynamo validates the wire
    // format. The backend sees only image parts for a frames binding.
    if !binding.media_inputs.contains_key(api.endpoint()) {
        wire(
            body,
            api,
            true,
            binding.dynamo_chat_video,
            binding.contract(body["model"].as_str().unwrap_or_default()),
        )?;
    }
    Ok(())
}

pub async fn request_scoped(
    body: &mut Value,
    model: &str,
    api: Api,
    binding: &Binding,
    scope: super::BindingScope<'_>,
    media: &media::Adapter,
    history_expanded: bool,
    reservation: &mut crate::transport::budget::Reservation,
) -> Result<Vec<String>> {
    let mut labels = apply_parameters(body, model, api, binding)?;
    validate_backend_controls(body, model, api, binding, history_expanded)?;
    let dynamo = binding.target == Target::Dynamo;
    if dynamo {
        dynamo_wire(body, api, binding, binding.family(model))?;
    }
    // Conversions depend on the submitted bytes and codec policy, not the caller.
    // The Worker includes kind, profile, policy version and MIME in its digest.
    // Keep this deployment-local domain separate from history and model routing.
    let worker_scope = opaque_id(scope.key, "shared-media-conversions/v1", &[]);
    let transform = media.transform_resolved(
        binding.contract(model),
        body,
        api,
        binding.media_owner(),
        binding.image_output.as_ref(),
        binding.media_inputs.get(api.endpoint()).copied(),
        Some(&worker_scope[3..]),
        reservation,
    );
    let rewrites = if binding.contract(model).kimi() {
        tokio::time::timeout(std::time::Duration::from_secs(210), transform)
            .await
            .map_err(|_| {
                ApiError::new(504, "media_conversion_timeout", "media_conversion_timeout")
            })??
    } else {
        transform.await?
    };
    if dynamo && (!rewrites.is_empty() || binding.media_inputs.contains_key(api.endpoint())) {
        wire(
            body,
            api,
            true,
            binding.dynamo_chat_video,
            binding.contract(body["model"].as_str().unwrap_or_default()),
        )?;
    }
    labels.extend(rewrites);
    if binding.target == Target::Router {
        let (tenant, key) = scope.legacy_or_active();
        let mut parts = vec![tenant, binding.namespace.as_str()];
        if !body["cache_salt"].is_null() {
            let salt = body["cache_salt"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ApiError::invalid("cache_salt", "Expected a nonempty string."))?;
            parts.extend(["client-salt", salt]);
        }
        body["cache_salt"] = json!(opaque_id(key, "cache-namespace", &parts));
    }
    Ok(labels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_thinking_reports_the_original_position_without_request_values() {
        for (block, field) in [
            (
                json!({"type":"thinking","thinking":"private","signature":42}),
                "signature",
            ),
            (json!({"type":"thinking","thinking":null}), "thinking"),
            (json!({"type":"thinking"}), "thinking"),
        ] {
            let mut body = json!({"messages":[
                {"role":"user","content":"private"},
                {"role":"assistant","content":[{"type":"text","text":"private"},block]}
            ]});
            let error = normalize_unsigned_thinking(&mut body).unwrap_err();
            let expected = format!("messages[1].content[1].{field}");
            assert_eq!(error.param.as_ref(), Some(&expected));
            assert!(error.message.starts_with(&expected));
            assert!(!error.message.contains("private"));
        }
    }

    #[test]
    fn unrelated_content_is_unchanged() {
        let mut body = json!({"messages":[
            {"role":"user","content":[{"type":"thinking","thinking":"x"}]},
            {"role":"assistant","content":[{"type":"redacted_thinking","data":"x"},42,null]}
        ]});
        let original = body.clone();
        assert!(!normalize_unsigned_thinking(&mut body).unwrap());
        assert_eq!(body, original);
    }
}
