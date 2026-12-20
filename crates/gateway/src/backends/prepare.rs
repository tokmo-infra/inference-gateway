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
    binding.target == Target::Dynamo
        && binding.profile == models::deepseek_controls::PROFILE
        && matches!(
            (model, binding.version.as_str()),
            ("deepseek-v4.1-flash-1017", "20261205-t01" | "20261205")
                | ("deepseek-v4.1-flash-1214", "20261214-t01")
        )
}

// DeepSeek's Messages input schema permits an absent/null signature. Dynamo
// requires a string but only consumes the thinking text. Keep opaque strings intact.
fn normalize_1214_thinking(body: &mut Value) -> Result<bool> {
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
                return Err(invalid("thinking", "a thinking block requires a string here"));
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
            return Err(ApiError::invalid(field, message));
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
    let kimi = body["model"] == "kimi-k3.1-pro";
    for slot in media::slots(body, api) {
        let part = body.pointer_mut(&slot.pointer).unwrap();
        let mode = part["type"].as_str().unwrap().to_owned();
        let kind = media::kind(&mode).unwrap();
        if dynamo && kind == "video" && !(api == Api::Chat && chat_video) {
            return Err(ApiError {
                status: 400,
                code: "video_not_supported".into(),
                message: "video_not_supported".into(),
                param: Some(slot.location),
            });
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
                if !part.as_object().unwrap().contains_key("detail") {
                    if let Some(detail) = detail {
                        part["detail"] = detail;
                    }
                }
            }
            if dynamo
                && !part["image_url"].is_string()
                && crate::protocol::errors::truthy(&part["file_id"])
            {
                return Err(ApiError {
                    status: 400,
                    code: "media_reference_not_supported".into(),
                    message: "media_reference_not_supported".into(),
                    param: Some(format!("{}.file_id", slot.location)),
                });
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
    body["model"] = json!(model);
    let mut labels = vec!["backend-contract".into()];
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
            && model == "deepseek-v4.1-flash-1214"
            && binding.deepseek_stateless_compat
            && ds41_dynamo_options(model, binding)
            && normalize_1214_thinking(body)?
        {
            labels.push("thinking:empty-signature".into());
        }
    }
    if api == Api::Chat && dynamo && binding.protocol_compat() {
        chat_compat_options(body, ds41_dynamo_options(model, binding), &mut labels)?;
    }
    let glm = models::glm::supports(model) && binding.profile == "official-first-v1";
    if api == Api::Chat && models::kimi_k3_chat::selected(model, binding) {
        models::kimi_k3_chat::apply(
            body.as_object_mut()
                .ok_or_else(|| ApiError::invalid("", "Expected an object."))?,
        )?;
        labels.push("kimi-k3-legacy-chat".into());
    }
    if models::effort::normalize(
        body,
        model,
        Family::resolve(model, binding.model_family.as_deref()),
        &binding.profile,
        api,
    ) {
        labels.push("effort:unsupported->max".into());
    }
    if api == Api::Responses
        && (binding.target != Target::Legacy
            || model == "kimi-k3.1-pro"
            || models::glm::supports(model))
    {
        responses::normalize(body)?;
        if dynamo
            && binding.protocol_compat()
            && binding.responses_rejects_max_tool_calls.unwrap_or(true)
        {
            responses::omit_builtin_tool_limit_for_client_functions(body)?;
        }
        media_wire(body, api, false, false)?;
    }
    if glm && api != Api::CountTokens {
        labels.extend(models::glm::apply(body, api)?);
        // Older native vLLM Responses schemas cannot represent `max`.
        // GLM policy has already put the exact validated effort in template args.
        if api == Api::Responses && binding.responses_effort_in_template {
            body["reasoning"].as_object_mut().unwrap().remove("effort");
        }
    }
    if Family::resolve(model, binding.model_family.as_deref()) == Family::DeepSeek {
        models::deepseek::normalize_reasoning_alias(body, api)?;
    }
    if api != Api::CountTokens && binding.target != Target::Legacy {
        match Family::resolve(model, binding.model_family.as_deref()) {
            Family::Kimi => labels.extend(models::kimi::apply(
                body,
                api,
                Some(binding.kimi_stream_include_usage),
            )?),
            Family::DeepSeek if binding.profile == models::deepseek_controls::PROFILE => {
                labels.push(models::deepseek_controls::apply_profile(body, api, binding.default_thinking_off)?.into());
            }
            Family::DeepSeek => models::deepseek::apply(body, api),
            Family::Generic => (),
        }
    }
    if let Some(limit) = binding.max_stop_sequences {
        let key = match api {
            Api::Chat => Some("stop"),
            Api::Messages => Some("stop_sequences"),
            _ => None,
        };
        if let Some(key) = key {
            if body[key]
                .as_array()
                .is_some_and(|values| values.len() > limit)
            {
                return Err(ApiError::invalid(
                    key,
                    format!("This backend supports at most {limit} stop strings."),
                ));
            }
        }
    }
    if api == Api::Responses {
        match binding.history_owner(model) {
            "shim" => {
                if !history_expanded
                    || body.get("previous_response_id").is_some()
                    || body.get("previous_input_messages").is_some()
                {
                    return Err(ApiError::invalid(
                        "previous_response_id",
                        "Resolve and expand authorized history before selecting this backend.",
                    ));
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
    if dynamo {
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
            && Family::resolve(model, binding.model_family.as_deref()) == Family::DeepSeek
            && body["stop_sequences"]
                .as_array()
                .is_some_and(|stops| !stops.is_empty())
        {
            // Stop strings are enforced by Dynamo. Ask it for the matched string
            // so its Messages converter can distinguish it from an ordinary EOS.
            body["nvext"]["extra_fields"] = json!(["stop_reason"]);
        }
        if api == Api::Responses
            && Family::resolve(model, binding.model_family.as_deref()) == Family::DeepSeek
        {
            if body["input"].is_null()
                && body["instructions"].as_str().is_some_and(|s| !s.is_empty())
            {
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
            media_wire(body, api, true, binding.dynamo_chat_video)?;
        }
    }
    // Conversions depend on the submitted bytes and codec policy, not the caller.
    // The Worker includes kind, profile, policy version and MIME in its digest.
    // Keep this deployment-local domain separate from history and model routing.
    let worker_scope = opaque_id(scope.key, "shared-media-conversions/v1", &[]);
    let transform = media.transform_with_policy(
        body,
        api,
        binding.media_owner(),
        binding.media_inputs.get(api.endpoint()).copied(),
        Some(&worker_scope[3..]),
        reservation,
    );
    let rewrites = if model == "kimi-k3.1-pro" {
        tokio::time::timeout(std::time::Duration::from_secs(210), transform)
            .await
            .map_err(|_| ApiError {
                status: 504,
                code: "media_conversion_timeout".into(),
                message: "media_conversion_timeout".into(),
                param: None,
            })??
    } else {
        transform.await?
    };
    if dynamo && (!rewrites.is_empty() || binding.media_inputs.contains_key(api.endpoint())) {
        media_wire(body, api, true, binding.dynamo_chat_video)?;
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
            (json!({"type":"thinking","thinking":"private","signature":42}), "signature"),
            (json!({"type":"thinking","thinking":null}), "thinking"),
            (json!({"type":"thinking"}), "thinking"),
        ] {
            let mut body = json!({"messages":[
                {"role":"user","content":"private"},
                {"role":"assistant","content":[{"type":"text","text":"private"},block]}
            ]});
            let error = normalize_1214_thinking(&mut body).unwrap_err();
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
        assert!(!normalize_1214_thinking(&mut body).unwrap());
        assert_eq!(body, original);
    }
}
