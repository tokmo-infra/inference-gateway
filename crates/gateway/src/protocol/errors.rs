//! Classify upstream failures without exposing backend text or credentials.
use crate::{error::ApiError, protocol::Api};
pub(crate) use super::request_errors::ClientFields;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub(super) const CONTEXT: &str = "prompt is too long: the input plus max_tokens exceeds this model's maximum context length. Shorten the input or lower max_tokens.";
const GENERIC: &str = "The upstream service returned an error. Please retry.";
pattern!(
    CTX,
    r"(?i)context length|context window|maximum context|too many tokens|prompt is too long|input is too long|maximum allowed length"
);
pattern!(GRAMMAR, r"(?i)grammar|json[_ ]schema");
pattern!(
    MEDIA,
    r"(?i)decoded media exceeds VLLM_MAX_MEDIA_REQUEST_DECODE_BYTES"
);
pattern!(
    MEDIA_BUDGET,
    r"(?i)VLLM_MAX_MEDIA_REQUEST_DECODE_BYTES=(\d{1,20})\s*\((\d{1,20}) bytes\)"
);
static PARAMS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\('body', '([A-Za-z_]{1,40})'",
        r"[Ii]nvalid value for '([A-Za-z_]{1,40})'",
        r"(?:^|\s)([A-Za-z_]{1,40}): ",
        r"'([A-Za-z_]{1,40})'",
    ]
    .into_iter()
    .map(|s| Regex::new(s).unwrap())
    .collect()
});
const ALLOWED: &[&str] = &[
    "messages",
    "model",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "reasoning_effort",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "top_k",
    "min_p",
    "stop",
    "seed",
    "n",
    "logit_bias",
    "logprobs",
    "top_logprobs",
    "presence_penalty",
    "frequency_penalty",
    "repetition_penalty",
    "stream",
    "stream_options",
    "user",
    "chat_template_kwargs",
    "input",
    "instructions",
    "reasoning",
    "text",
    "max_output_tokens",
    "previous_response_id",
    "store",
    "system",
    "thinking",
    "metadata",
    "modalities",
    "prompt_cache_options",
];

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.),
    }
}
fn param(text: &str) -> Option<String> {
    if GRAMMAR.is_match(text) {
        return Some("response_format".into());
    }
    for regex in PARAMS.iter() {
        for capture in regex.captures_iter(text).take(21) {
            let name = capture.get(1).unwrap().as_str();
            if ALLOWED.contains(&name) {
                return Some(name.into());
            }
        }
    }
    None
}

#[derive(Debug)]
pub struct Classified {
    pub class: &'static str,
    pub error: ApiError,
}

// Keep the public status and retry semantics. Extract only bounded numbers
// from recognized diagnostics; the rest may contain request or host data.
fn limit_message(status: u16, text: &str) -> Option<String> {
    let text = text.trim();
    match status {
        429 if text == "Prefill queue deadline exceeded" => Some(
            "The request timed out in the model queue before generation started. Retry with backoff.".into(),
        ),
        429 => {
            let seconds = text.strip_prefix("Predicted prefill wait exceeds ")?
                .strip_suffix(" seconds")?.parse::<u32>().ok()?;
            (seconds > 0).then(|| format!("The estimated wait in the model queue exceeds {seconds} seconds. Retry with backoff."))
        }
        413 => {
            let mib = text.strip_prefix("Request body exceeds the limit of ")?
                .strip_suffix(" MB set by DYN_HTTP_BODY_LIMIT_MB")?.parse::<u32>().ok()?;
            (mib > 0).then(|| format!("The request body exceeds the {mib} MiB limit. Reduce the total size of the JSON body, including encoded media."))
        }
        _ => None,
    }
}

pub fn classify(status: u16, text: &str) -> Classified {
    let (class, status, code, message, param) = if MEDIA.is_match(text) {
        let detail = MEDIA_BUDGET
            .captures(text)
            .map(|m| {
                format!(
                    " Limit: {} bytes; accounted at rejection: {} bytes.",
                    &m[1], &m[2]
                )
            })
            .unwrap_or_default();
        (
            "too_large",
            413,
            "request_too_large",
            format!(
                "The aggregate decoded media exceeds the request memory budget.{detail} Reduce image dimensions or unnecessary media in conversation history."
            ),
            None,
        )
    } else if matches!(status, 400 | 413 | 422) && CTX.is_match(text) {
        (
            "context",
            400,
            "context_length_exceeded",
            CONTEXT.into(),
            Some("messages".into()),
        )
    } else if matches!(status, 400 | 422) {
        if let Some(p) = param(text) {
            (
                "param",
                400,
                "invalid_parameter",
                format!("Invalid value for parameter '{p}'."),
                Some(p),
            )
        } else {
            (
                "invalid",
                400,
                "invalid_request",
                "The request is invalid. Check the parameters and the message format.".into(),
                None,
            )
        }
    } else {
        let (class, ret, code, message) = match status {
            404 => (
                "not_found",
                404,
                "not_found",
                "The requested path or model was not found.",
            ),
            405 => (
                "method",
                405,
                "method_not_supported",
                "This HTTP method is not supported on this path.",
            ),
            408 => ("timeout", 408, "request_timeout", "The request timed out."),
            413 => (
                "too_large",
                413,
                "request_too_large",
                "The request is too large.",
            ),
            429 => (
                "busy",
                429,
                "rate_limited",
                "The service is busy. Please retry shortly.",
            ),
            503 => (
                "unavailable",
                503,
                "service_unavailable",
                "The service is temporarily unavailable. Please retry shortly.",
            ),
            504 => (
                "timeout",
                504,
                "upstream_timeout",
                "The upstream service timed out. Please retry.",
            ),
            401 | 403 => ("upstream", 502, "upstream_error", GENERIC),
            400..=499 => (
                "client",
                status,
                "request_failed",
                "The request could not be processed.",
            ),
            500..=599 => ("upstream", status, "upstream_error", GENERIC),
            _ => ("upstream", 502, "upstream_error", GENERIC),
        };
        (class, ret, code, limit_message(status, text).unwrap_or_else(|| message.into()), None)
    };
    Classified {
        class,
        error: ApiError {
            status,
            code: code.into(),
            message,
            param,
        },
    }
}

fn string(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}
fn body_text(parsed: Option<&Value>, raw: &[u8]) -> String {
    match parsed {
        Some(Value::Object(v)) => v
            .get("error")
            .and_then(|e| e.get("message"))
            .filter(|v| !v.is_null())
            .or_else(|| {
                ["message", "detail", "error"]
                    .iter()
                    .find_map(|k| v.get(*k).filter(|v| !v.is_null()))
            })
            .map(string)
            .unwrap_or_else(|| String::from_utf8_lossy(raw).into_owned()),
        _ => String::from_utf8_lossy(raw).into_owned(),
    }
}

pub fn from_body(status: u16, raw: &[u8]) -> Classified {
    let parsed = serde_json::from_slice(raw).ok();
    classify(status, &body_text(parsed.as_ref(), raw))
}

pub fn from_http_body(status: u16, raw: &[u8], api: Api, clipped: bool) -> Classified {
    from_http_with_fields(status, raw, api, clipped, &ClientFields::default())
}

pub(crate) fn from_http_with_fields(status: u16, raw: &[u8], api: Api, clipped: bool, fields: &ClientFields) -> Classified {
    if clipped {
        return classify(status, "");
    }
    let parsed = serde_json::from_slice::<Value>(raw).ok();
    let text = body_text(parsed.as_ref(), raw);
    if matches!(status, 400 | 422)
        && let Some(classified) = super::request_errors::classify(api, parsed.as_ref(), &text, fields)
    {
        return classified;
    }
    let mut classified = classify(status, &text);
    if matches!(status, 400 | 422) {
        if classified.class == "context" && api == Api::Responses {
            classified.error.param = Some("input".into());
        } else if matches!(classified.class, "invalid" | "param") {
            // A field name mentioned in free text is not necessarily the rejected parameter.
            let path = parsed
                .as_ref()
                .and_then(|body| super::diagnostics::parameter(body, api));
            if path.is_none() || classified.error.param != path {
                classified = classify(status, "");
                classified.error.param = path;
            }
        }
    }
    if classified.class == "invalid" {
        classified.error.message = match &classified.error.param {
            Some(p) => format!("Check the value and format of '{p}'. Include the request ID if you contact support."),
            None => "Request validation failed. Check the parameters and message format. Include the request ID if you contact support.".into(),
        };
    } else if classified.class == "upstream" && (500..=599).contains(&status) {
        classified.error.message = format!("The service could not complete the request (HTTP {status}). Include the request ID if you contact support.");
    }
    classified
}
fn code(values: &[&Value]) -> Option<u16> {
    values.iter().find_map(|v| {
        v.as_u64().and_then(|n| u16::try_from(n).ok()).or_else(|| {
            v.as_str()
                .filter(|s| s.len() == 3 && s.chars().all(|c| c.is_ascii_digit()))
                .and_then(|s| s.parse().ok())
        })
    })
}
fn stream_class(api: Api, status: Option<u16>, kinds: &[&Value], text: &str, body: &Value) -> Classified {
    let kinds: Vec<_> = kinds
        .iter()
        .filter_map(|v| v.as_str())
        .map(str::to_lowercase)
        .collect();
    let has = |names: &[&str]| kinds.iter().any(|v| names.contains(&v.as_str()));
    if status.is_none() || matches!(status, Some(400 | 422)) {
        if let Some(mapped) = super::request_errors::classify(api, Some(body), text, &ClientFields::default()) {
            return mapped;
        }
        if has(&["context_length_exceeded"]) || CTX.is_match(text) {
            let mut result = classify(400, CONTEXT);
            if api == Api::Responses {
                result.error.param = Some("input".into());
            }
            return result;
        }
    }
    let s = if let Some(s @ 400..=599) = status {
        s
    } else if has(&["rate_limit_error", "rate_limit_exceeded", "rate_limited", "engine_overloaded_error"]) {
        429
    } else if has(&["overloaded_error", "service_unavailable"]) {
        503
    } else if has(&["not_found_error", "not_found"]) {
        404
    } else if has(&["request_too_large"]) {
        413
    } else if has(&[
        "invalid_request_error",
        "invalid_prompt",
        "invalid_request",
        "invalid_parameter",
        "unsupported_parameter",
        "bad_request",
    ]) {
        400
    } else {
        500
    };
    classify(s, text)
}
fn response_code(class: &str) -> &'static str {
    match class {
        "context" => "context_length_exceeded",
        "busy" => "rate_limit_exceeded",
        "param" | "invalid" | "client" | "not_found" | "too_large" => "invalid_prompt",
        _ => "server_error",
    }
}


pub fn sanitize_event(value: &mut Value) {
    sanitize_api_event(value, Api::Chat);
}

pub(super) fn sanitize_api_event(value: &mut Value, api: Api) {
    if !value.is_object() {
        return;
    }
    let e = &value["error"];
    if e.is_object() || e.as_str().is_some_and(|s| !s.is_empty()) {
        let message = if e.is_string() {
            string(e)
        } else {
            e.get("message").map(string).unwrap_or_default()
        };
        if value["type"].as_str() == Some("error") {
            let status =
                code(&[&e["code"]]).or_else(|| (e["type"] == "timeout_error").then_some(504));
            let c = stream_class(api, status, &[&e["type"], &e["code"]], &message, value);
            let (kind, message) = if e["type"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("overloaded_error"))
                || c.class == "unavailable"
                || c.error.status == 529
            {
                (
                    "overloaded_error",
                    "The service is overloaded. Please retry shortly.".into(),
                )
            } else {
                (c.error.messages_type(), c.error.message)
            };
            value["error"] = json!({"type":kind,"message":message});
        } else {
            let c = stream_class(
                api,
                code(&[&e["code"], &value["code"]]),
                &[&e["type"], &e["code"]],
                &message,
                value,
            );
            value["error"] = c.error.envelope(false)["error"].take();
            if value["object"].as_str() == Some("error") {
                for k in ["object", "message", "code", "param", "type"] {
                    value.as_object_mut().unwrap().remove(k);
                }
            }
        }
    } else if value["object"].as_str() == Some("error") {
        let c = stream_class(
            api,
            code(&[&value["code"]]),
            &[&value["type"], &value["code"]],
            &value["message"].as_str().unwrap_or_default(),
            value,
        );
        *value = c.error.envelope(false);
    } else if value["type"] == "error"
        && (value.get("message").is_some() || value.get("code").is_some())
    {
        let c = stream_class(
            api,
            code(&[&value["code"]]),
            &[&value["code"]],
            value["message"].as_str().unwrap_or_default(),
            value,
        );
        value["code"] = json!(response_code(c.class));
        value["message"] = json!(c.error.message);
        value["param"] = json!(c.error.param);
        value.as_object_mut().unwrap().remove("details");
    } else if value
        .get("response")
        .is_some_and(|r| r.get("error").is_some_and(|e| e.is_object() && truthy(e)))
        && (value["type"] == "response.failed" || value["response"]["status"] == "failed")
    {
        let e = &value["response"]["error"];
        let c = stream_class(
            api,
            code(&[&e["code"]]),
            &[&e["code"]],
            e["message"].as_str().unwrap_or_default(),
            &value["response"],
        );
        value["response"]["error"] =
            json!({"code":response_code(c.class),"message":c.error.message});
    }
}

/// A stream may already have delivered tokens. Never suggest a blind retry or
/// echo parser diagnostics, which may include fragments of the response.
pub(crate) fn stream_failure(api: Api, code: &str) -> Value {
    let (code, message) = match code {
        "upstream_timeout" => ("upstream_timeout", "The response timed out before the stream completed."),
        "upstream_read_failed" => ("upstream_read_failed", "The connection ended before the response stream completed."),
        "stream_protocol_error" => ("stream_protocol_error", "The response stream contained an invalid or incomplete event."),
        "responses_compatibility_error" => ("responses_compatibility_error", "The response could not be converted to the requested streaming format."),
        "history_unavailable" => ("history_unavailable", "The conversation could not be saved. Check the response status before continuing."),
        _ => ("upstream_error", "The response stream ended before completion."),
    };
    match api {
        Api::Messages => json!({"type":"error","error":{"type":if code == "upstream_timeout" { "timeout_error" } else { "api_error" },"message":message}}),
        Api::Responses => {
            json!({"type":"error","code":"server_error","message":message,"param":null})
        }
        _ => json!({"error":{"type":"server_error","code":code,"message":message,"param":null}}),
    }
}

pub fn neutral_stream_error(api: Api) -> Value {
    stream_failure(api, "upstream_error")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify_http(api: Api, body: &str) -> Classified {
        from_http_body(400, body.as_bytes(), api, false)
    }

    #[test]
    fn maps_tool_name_and_output_limit_errors_to_safe_public_fields() {
        let empty = classify_http(
            Api::Chat,
            r#"{"message":"Validation: Function name at index 3 cannot be empty"}"#,
        );
        assert_eq!(empty.error.code, "invalid_tool_name");
        assert_eq!(empty.error.param.as_deref(), Some("tools[3].function.name"));
        assert_eq!(
            empty.error.message,
            "Function name must be a non-empty string."
        );

        let cap = classify_http(
            Api::Chat,
            r#"{"message":"Validation: Max tokens must not exceed 1048576, got 10216308"}"#,
        );
        assert_eq!(cap.error.code, "max_tokens_out_of_range");
        assert_eq!(cap.error.param.as_deref(), Some("max_tokens"));
        assert!(cap.error.message.contains("1048576"));
        assert!(cap.error.message.contains("10216308"));
    }

    #[test]
    fn tool_arguments_expose_only_the_indexed_field() {
        let text = "Validation: `messages[2].tool_calls[1].function.arguments` must be a valid JSON object string: private diagnostic";
        let body = json!({"message":text}).to_string();
        let error = classify_http(Api::Chat, &body).error;
        assert_eq!(error.code, "invalid_tool_arguments");
        assert_eq!(error.param.as_deref(), Some("messages[2].tool_calls[1].function.arguments"));
        assert!(!error.message.contains("private"));
        assert_ne!(classify_http(Api::Responses, &body).error.code, "invalid_tool_arguments");
    }

    #[test]
    fn messages_http_and_stream_errors_use_public_status_without_leaking_backend_data() {
        for (status, kind) in [
            (401, "api_error"), (403, "api_error"), (404, "not_found_error"),
            (409, "conflict_error"), (413, "request_too_large"), (429, "rate_limit_error"),
            (504, "timeout_error"), (529, "overloaded_error"),
        ] {
            let error = classify(status, "private").error;
            assert_eq!(error.envelope(true)["error"]["type"], kind);
            let mut event = json!({"type":"error","error":{"code":status,"message":"private"}});
            sanitize_event(&mut event);
            assert_eq!(event["error"]["type"], kind);
            assert!(!event.to_string().contains("private"));
        }
        let mut event = json!({"type":"error","error":{"type":"timeout_error","message":"private"}});
        sanitize_event(&mut event);
        assert_eq!(event["error"]["type"], "timeout_error");
        let mut error = ApiError::invalid("image", "invalid image");
        for (status, kind) in [(401, "authentication_error"), (402, "billing_error"), (403, "permission_error"), (413, "request_too_large")] {
            error.status = status;
            assert_eq!(error.envelope(true)["error"]["type"], kind);
            assert_eq!(error.envelope(false)["error"]["type"], "invalid_request_error");
        }
    }

    #[test]
    fn preserves_actionable_rejections_without_returning_internal_text() {
        for (status, reason, detail, code) in [
            (429, "Prefill queue deadline exceeded", "timed out in the model queue", "rate_limited"),
            (429, "Predicted prefill wait exceeds 60 seconds", "exceeds 60 seconds", "rate_limited"),
            (413, "Request body exceeds the limit of 45 MB set by DYN_HTTP_BODY_LIMIT_MB", "45 MiB", "request_too_large"),
            (400, "Unknown or duplicate tool result ID (parameter=tool_call_id)", "tool_call_id", "invalid_tool_call_id"),
        ] {
            let raw = json!({"error":{"message":reason}}).to_string();
            let e = from_http_body(status, raw.as_bytes(), Api::Chat, false).error;
            assert_eq!((e.status, e.code.as_str()), (status, code));
            assert!(e.message.contains(detail));
            assert!(!e.message.contains("DYN_"));
        }
        let raw = r#"{"error":{"param":"messages","code":"missing_required_parameter","message":"PRIVATE_SENTINEL"}}"#;
        let e = classify_http(Api::Chat, raw).error;
        assert_eq!(e.code, "missing_required_parameter");
        assert_eq!(e.param.as_deref(), Some("messages"));
        assert!(!e.message.contains("PRIVATE_SENTINEL"));
        assert_eq!(classify(429, "Predicted prefill wait exceeds 60 seconds PRIVATE_SENTINEL").error.message, classify(429, "").error.message);
        let mut event = json!({"error":{"code":"engine_overloaded_error", "message":"Predicted prefill wait exceeds 60 seconds"}});
        sanitize_api_event(&mut event, Api::Chat);
        assert_eq!(event["error"]["code"], "rate_limited");
        assert!(event["error"]["message"].as_str().unwrap().contains("60 seconds"));
        assert!(!stream_failure(Api::Chat, "PRIVATE_SENTINEL").to_string().contains("PRIVATE_SENTINEL"));
        assert_eq!(stream_failure(Api::Messages, "upstream_timeout")["error"]["type"], "timeout_error");
        assert!(stream_failure(Api::Responses, "stream_protocol_error")["message"].as_str().unwrap().contains("event"));
    }

    #[test]
    fn output_limits_refer_to_the_callers_protocol() {
        for (api, field) in [(Api::Chat, "max_completion_tokens"), (Api::Responses, "max_output_tokens"), (Api::Messages, "max_tokens")] {
            let error = classify_http(api, r#"{"message":"Validation: Max completion tokens must not exceed 393216, got 393217"}"#).error;
            assert_eq!(error.code, "max_tokens_out_of_range");
            assert_eq!(error.param.as_deref(), Some(field));
            assert!(error.message.contains("393216") && error.message.contains("393217") && error.message.contains("over the limit by 1"));
        }
    }

    #[test]
    fn prompt_overflow_keeps_counts_across_http_and_streams() {
        let details = json!({"type":"context_length", "limit":1048576, "actual":1178831,
                             "input_tokens":1178831, "private":"PRIVATE_SENTINEL"});
        let body = json!({"message":"Invalid request", "type":"invalid_request_error",
                          "code":400, "details":details});
        for (api, field) in [(Api::Chat, "messages"), (Api::Messages, "messages"), (Api::Responses, "input")] {
            let c = classify_http(api, &body.to_string());
            assert_eq!(c.error.status, 400);
            assert_eq!(c.error.code, "context_length_exceeded");
            assert_eq!(c.error.param.as_deref(), Some(field));
            for detail in ["1178831", "1048576", "130255", "Shorten the input"] {
                assert!(c.error.message.contains(detail));
            }
            assert!(!c.error.message.contains("reduce the requested output"));
            let mut event = match api {
                Api::Messages => json!({"type":"error", "error":body}),
                Api::Responses => json!({"type":"response.failed", "response":{"error":body}}),
                _ => json!({"error":body}),
            };
            sanitize_api_event(&mut event, api);
            assert!(event.to_string().contains(&c.error.message));
            assert!(!event.to_string().contains("PRIVATE_SENTINEL"));
        }
        let mut server = json!({"error":{"code":503, "details":details}});
        sanitize_api_event(&mut server, Api::Chat);
        assert_eq!(server["error"]["code"], "service_unavailable");
    }

    #[test]
    fn maps_structured_context_and_endpoint_specific_rejections() {
        let context = classify_http(
            Api::Chat,
            r#"{"message":"Invalid request","details":{"type":"context_length","limit":1048576,"actual":1605601}}"#,
        );
        assert_eq!(context.error.code, "context_length_exceeded");
        assert_eq!(context.error.param.as_deref(), Some("messages"));
        assert!(context.error.message.contains("1605601"));
        assert!(context.error.message.contains("557025"));
        assert!(!context.error.message.contains("input contains"));

        let server_tool = classify_http(
            Api::Messages,
            r#"{"message":"Validation: tools[2]: server tool type \"computer_20250124\" is not supported"}"#,
        );
        assert_eq!(server_tool.error.code, "unsupported_tool_type");
        assert_eq!(server_tool.error.param.as_deref(), Some("tools[2].type"));

        let file = classify_http(
            Api::Responses,
            r#"{"message":"Validation: Failed to convert responses request: File input content is not yet supported"}"#,
        );
        assert_eq!(file.error.code, "unsupported_content_type");
        assert_eq!(file.error.param.as_deref(), Some("input"));
    }

    #[test]
    fn keeps_unknown_or_clipped_upstream_errors_generic() {
        let unknown = classify_http(
            Api::Chat,
            r#"{"message":"secret prompt and api_key=sk-test must not escape"}"#,
        );
        assert_eq!(unknown.error.code, "invalid_request");
        assert_eq!(unknown.error.param, None);
        assert!(!unknown.error.message.contains("sk-test"));

        let established = classify_http(
            Api::Chat,
            r#"{"error":{"param":"prompt_cache_options","message":"Invalid value for 'prompt_cache_options'. private-value"}}"#,
        );
        assert_eq!(established.error.code, "invalid_parameter");
        assert_eq!(established.error.param.as_deref(), Some("prompt_cache_options"));
        assert_eq!(established.error.message, "Invalid value for parameter 'prompt_cache_options'.");

        let ambiguous = classify_http(
            Api::Chat,
            r#"{"error":{"param":"messages","message":"Invalid value for 'temperature'. private-value"}}"#,
        );
        assert_eq!(ambiguous.error.code, "invalid_request");
        assert_eq!(ambiguous.error.param.as_deref(), Some("messages"));
        assert!(!ambiguous.error.message.contains("private-value"));

        let clipped = from_http_body(
            400,
            br#"{"message":"secret clipped backend detail"#,
            Api::Chat,
            true,
        );
        assert_eq!(clipped.error.code, "invalid_request");
        assert_eq!(clipped.error.param, None);
        assert!(!clipped.error.message.contains("secret"));

        let server = from_http_body(500, br#"{"message":"backend stack trace"}"#, Api::Chat, false);
        assert_eq!(server.error.status, 500);
        assert_eq!(server.error.code, "upstream_error");
        assert!(server.error.message.contains("HTTP 500"));
        assert!(!server.error.message.contains("stack trace"));
        assert!(unknown.error.message.contains("request ID"));
    }
}
