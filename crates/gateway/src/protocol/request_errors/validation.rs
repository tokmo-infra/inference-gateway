//! Translate only recognized validation forms. Do not echo rejected values,
//! arbitrary choices, schema contents, or upstream-only parameter names.
use super::{Api, Classified, at, diagnostics, reject};
use serde_json::Value;

// Only keep bounded, client-supplied extension names, never the request body.
// The public schema handles standard fields without any per-request copy.
#[derive(Default)]
pub(crate) struct ClientFields(Vec<String>);

impl ClientFields {
    pub(crate) fn capture(body: &Value) -> Self {
        let Some(obj) = body.as_object() else {
            return Self::default();
        };
        let names = obj
            .keys()
            .take(64)
            .filter(|s| {
                if s.len() > 40
                    || !s.starts_with(|c: char| c.is_ascii_alphabetic())
                    || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    || diagnostics::known_root(s)
                {
                    return false;
                }
                let name = s.to_ascii_lowercase();
                ![
                    "secret",
                    "password",
                    "passwd",
                    "credential",
                    "authorization",
                    "cookie",
                    "api_key",
                    "apikey",
                    "access_token",
                    "bearer",
                    "private_key",
                    "sk_",
                ]
                .iter()
                .any(|k| name.contains(k))
            })
            .cloned()
            .collect();
        Self(names)
    }

    fn allows(&self, key: &str) -> bool {
        diagnostics::known_root(key) || self.0.iter().any(|s| s == key)
    }
}

fn unsupported(api: Api, names: &[&str], fields: &ClientFields) -> Classified {
    let mut known: Vec<_> = names
        .iter()
        .copied()
        .filter(|key| fields.allows(key))
        .collect();
    known.sort_unstable();
    known.dedup();
    let all = known.len() == names.len();
    let param = (all && known.len() == 1).then(|| known[0].to_owned());
    let message = match known.as_slice() {
        ["reasoning"] if all && api == Api::Chat =>
            "Unsupported parameter: 'reasoning'. Use 'reasoning_effort' for Chat Completions.".into(),
        ["output_config"] if all && api == Api::Chat =>
            "Unsupported parameter: 'output_config'. Use 'reasoning_effort' for thinking or 'response_format' for structured output.".into(),
        ["reasoning_effort"] if all && api == Api::Responses =>
            "Unsupported parameter: 'reasoning_effort'. Use 'reasoning.effort' for Responses.".into(),
        [key] if all => format!("Unsupported parameter: '{key}'. Remove it or check the field name for this endpoint."),
        [] => "This endpoint rejected an unsupported parameter. Check the request field names and remove unsupported options.".into(),
        _ => {
            let more = if all { "" } else { " and other fields" };
            format!("Unsupported parameters: {}{more}. Check the field names for this endpoint.", known.join(", "))
        }
    };
    reject("unsupported_parameter", param, message)
}

pub(super) fn extra(api: Api, key: &str, fields: &ClientFields) -> Classified {
    unsupported(api, &[key], fields)
}

pattern!(
    UNSUPPORTED,
    concat!(
        r"^Unsupported parameter\(s\): `[A-Za-z_][A-Za-z_0-9]{0,63}`",
        r"(?:, `[A-Za-z_][A-Za-z_0-9]{0,63}`){0,15}$"
    )
);
pattern!(
    SINGLE,
    r"^(?:Unknown|Unsupported|Unrecognized) parameter: '([A-Za-z_][A-Za-z_0-9]{0,63})'[.]?$"
);
pattern!(
    RANGE,
    concat!(
        r"^([a-zA-Z_ ]{1,28}) must be between (-?[0-9]{1,6}(?:\.[0-9]{1,6})?)",
        r" and (-?[0-9]{1,6}(?:\.[0-9]{1,6})?), got -?[0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$"
    )
);
pattern!(
    EMPTY_STOP,
    r"^Stop sequence at index ([0-9]{1,6}) cannot be empty$"
);
pattern!(
    COUNT,
    r"^Maximum of ([0-9]{1,6}) (stop sequences allowed|tools are supported), got [0-9]+$"
);

pub(super) fn classify(api: Api, text: &str, fields: &ClientFields) -> Option<Classified> {
    if UNSUPPORTED.is_match(text) {
        let names: Vec<_> = text.split('`').skip(1).step_by(2).collect();
        return Some(unsupported(api, &names, fields));
    }
    if let Some(c) = SINGLE.captures(text) {
        return Some(extra(api, &c[1], fields));
    }
    if let Some(c) = RANGE.captures(text) {
        let name = c[1].to_ascii_lowercase().replace(' ', "_");
        let path = diagnostics::public_path(&name, api)?;
        return Some(at(
            "parameter_out_of_range",
            &path,
            format!("{path} must be between {} and {}.", &c[2], &c[3]),
        ));
    }
    if let Some(c) = EMPTY_STOP.captures(text) {
        let path = diagnostics::public_path("stop", api)?;
        return Some(at(
            "invalid_parameter",
            &format!("{path}[{}]", &c[1]),
            "Stop sequences must not be empty.",
        ));
    }
    if let Some(c) = COUNT.captures(text) {
        let path = diagnostics::public_path(
            if c[2].starts_with("stop") {
                "stop"
            } else {
                "tools"
            },
            api,
        )?;
        return Some(at(
            "parameter_out_of_range",
            &path,
            format!("{path} accepts at most {} entries.", &c[1]),
        ));
    }
    let (key, code, msg) = match text {
        "Top_k must be null or greater than or equal to -1" => (
            "top_k",
            "parameter_out_of_range",
            "top_k must be null or at least -1.",
        ),
        "Stop sequence cannot be empty" => (
            "stop",
            "invalid_parameter",
            "Stop sequences must not be empty.",
        ),
        "Only one of temperature or top_p should be set (not both)" => (
            "top_p",
            "conflicting_parameters",
            "Set either temperature or top_p, not both.",
        ),
        "User ID cannot be empty" => ("user", "invalid_parameter", "user must not be empty."),
        "`response_format.json_schema.name` cannot be empty" => (
            "response_format.json_schema.name",
            "invalid_parameter",
            "Provide a non-empty JSON schema name.",
        ),
        "`response_format.json_schema.schema` is required when `response_format.type` is `json_schema`" => {
            (
                "response_format.json_schema.schema",
                "missing_required_parameter",
                "Provide the JSON schema object.",
            )
        }
        s if s.starts_with("`response_format.json_schema.schema` must be a JSON object, got ") => (
            "response_format.json_schema.schema",
            "invalid_parameter_type",
            "Expected a JSON schema object.",
        ),
        _ => return None,
    };
    Some(at(code, &diagnostics::public_path(key, api)?, msg))
}

pub(super) const CHAT_TOOL_CHOICE: &str = "Use auto, none, required, or a function selection object with function.name matching a declared tool.";

pub(super) fn schema(
    api: Api,
    path: Option<&str>,
    rest: &str,
    fields: &ClientFields,
) -> Option<Classified> {
    if let Some((key, _)) = rest
        .strip_prefix("unknown field `")
        .and_then(|s| s.split_once("`, expected "))
    {
        if let Some(parent) = path {
            let name = diagnostics::public_path(&format!("{parent}.{key}"), api)
                .unwrap_or_else(|| parent.into());
            return Some(at(
                "unsupported_parameter",
                &name,
                "Check this object's field names and remove unsupported options.",
            ));
        }
        return Some(extra(api, key, fields));
    }
    if let Some((key, _)) = rest
        .strip_prefix("duplicate field `")
        .and_then(|s| s.split_once('`'))
    {
        let full = path.map_or_else(|| key.into(), |p| format!("{p}.{key}"));
        let path = diagnostics::public_path(&full, api)?;
        return Some(at(
            "duplicate_parameter",
            &path,
            "Provide this field only once.",
        ));
    }
    let (code, message) = if rest.starts_with("unknown variant ") {
        (
            "invalid_parameter_value",
            "Unsupported option. Check the allowed values for this field.",
        )
    } else if rest.starts_with("invalid type: ") || rest.starts_with("invalid value: ") {
        let expected = rest
            .rsplit_once(", expected ")
            .map(|(_, s)| s.split(" at line ").next().unwrap_or_default());
        let msg = match expected {
            Some("a boolean" | "a bool" | "bool") => "Expected a boolean.",
            Some("a string" | "string") => "Expected a string.",
            Some("an integer" | "i32" | "u32" | "i64" | "u64" | "u16" | "u8") => {
                "Expected an integer in the supported range."
            }
            Some("f32" | "f64" | "a number") => "Expected a number.",
            Some("a sequence" | "an array") => "Expected an array.",
            Some("a map" | "an object") => "Expected an object.",
            _ => "Check the field type and allowed values.",
        };
        (
            if rest.starts_with("invalid type: ") {
                "invalid_parameter_type"
            } else {
                "invalid_parameter_value"
            },
            msg,
        )
    } else if rest.starts_with("data did not match any variant of untagged enum ") {
        let kind = rest
            .strip_prefix("data did not match any variant of untagged enum ")?
            .split_whitespace()
            .next()?;
        let key = match kind {
            "ChatCompletionRequestSystemMessageContent" => {
                let path = path
                    .map(str::to_owned)
                    .or_else(|| diagnostics::public_path("messages", api))?;
                return Some(at(
                    "invalid_content",
                    &path,
                    "System messages accept text only. Move image blocks to a user message.",
                ));
            }
            "ChatCompletionRequestUserMessageContent"
            | "ChatCompletionRequestAssistantMessageContent"
            | "ChatCompletionRequestToolMessageContent"
            | "ChatCompletionRequestMessage"
            | "AnthropicMessageContent" => "messages",
            "ChatCompletionToolChoiceOption" | "ToolChoice" | "AnthropicToolChoice" => "tool_choice",
            "InputItemWire" if api == Api::Responses => "input",
            "StopConfiguration" => "stop",
            _ => return None,
        };
        let path = path
            .map(str::to_owned)
            .or_else(|| diagnostics::public_path(key, api))?;
        return Some(at(
            "invalid_request_schema",
            &path,
            if key == "messages" {
                "Check each message's role, content type and required content block fields."
            } else if key == "tool_choice" && api == Api::Chat {
                CHAT_TOOL_CHOICE
            } else if key == "tool_choice" && api == Api::Messages {
                "Use a tool_choice object with type auto, any, none, or tool. Include name for a specific tool."
            } else if key == "input" {
                "Check the type and required fields of each Responses input item."
            } else {
                "Check this field's JSON structure and supported options."
            },
        ));
    } else {
        return None;
    };
    Some(reject(code, path.map(str::to_owned), message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::errors::{from_http_body, from_http_with_fields, sanitize_api_event};
    use serde_json::json;

    fn chat(text: &str) -> crate::error::ApiError {
        from_http_body(
            400,
            json!({"message":text}).to_string().as_bytes(),
            Api::Chat,
            false,
        )
        .error
    }

    #[test]
    fn chat_reasoning_rejection_keeps_a_useful_field_and_an_endpoint_specific_hint() {
        let raw=br#"{"message":"Validation: Unsupported parameter(s): `reasoning`","type":"Bad Request","code":400}"#;
        let e = from_http_body(400, raw, Api::Chat, false).error;
        assert_eq!(e.status, 400);
        assert_eq!(
            e.envelope(false)["error"],
            json!({
                "type":"invalid_request_error","param":"reasoning","code":"unsupported_parameter",
                "message":"Unsupported parameter: 'reasoning'. Use 'reasoning_effort' for Chat Completions."
            })
        );
        let other = from_http_body(400, raw, Api::Responses, false).error;
        assert!(!other.message.contains("Chat Completions"));
        for (status, clipped) in [(500, false), (400, true)] {
            let error = from_http_body(status, raw, Api::Chat, clipped).error;
            assert_eq!(error.param, None);
            assert!(!error.message.contains("reasoning"));
        }
    }

    #[test]
    fn extensions_require_an_exact_client_key_and_never_copy_values_or_untrusted_text() {
        let fields = ClientFields::capture(
            &json!({"temprature":"private","api_key":"private","password":"private","meta":{"nested":"private"}}),
        );
        let map = |text: &str| {
            from_http_with_fields(
                400,
                json!({"error":{"message":text}}).to_string().as_bytes(),
                Api::Chat,
                false,
                &fields,
            )
            .error
        };
        assert_eq!(
            map("Unknown parameter: 'temprature'.").param.as_deref(),
            Some("temprature")
        );
        let e = map("Unsupported parameter(s): `temprature`");
        assert_eq!(e.param.as_deref(), Some("temprature"));
        let e = map("Unsupported parameter(s): `temprature`, `reasoning`, `server_only`");
        assert!(e.message.contains("reasoning, temprature"));
        assert!(!e.message.contains("server_only"));
        assert_eq!(e.param, None);
        for key in [
            "api_key",
            "password",
            "nested",
            "server_only",
            "secret-key",
            "https://private",
            "reasoning` private `",
            "a\nb",
        ] {
            let e = map(&format!("Unsupported parameter(s): `{key}`"));
            assert_eq!(e.param, None);
            assert!(!e.message.contains(key));
        }
        let e = map("Unsupported parameter(s): `reasoning` input_value=private");
        assert_eq!(e.code, "invalid_request");
        assert!(!e.message.contains("private"));
    }

    #[test]
    fn numeric_limits_and_stop_items_omit_values() {
        for (reason, key, code) in [
            (
                "Top_logprobs must be between 0 and 20, got 87",
                "top_logprobs",
                "parameter_out_of_range",
            ),
            (
                "Frequency penalty must be between -2 and 2, got 87",
                "frequency_penalty",
                "parameter_out_of_range",
            ),
            (
                "Maximum of 32 stop sequences allowed, got 87",
                "stop",
                "parameter_out_of_range",
            ),
            (
                "Stop sequence at index 2 cannot be empty",
                "stop[2]",
                "invalid_parameter",
            ),
            (
                "`response_format.json_schema.schema` must be a JSON object, got 87",
                "response_format.json_schema.schema",
                "invalid_parameter_type",
            ),
        ] {
            let e = chat(&format!("Validation: {reason}"));
            assert_eq!(e.code, code);
            assert_eq!(e.param.as_deref(), Some(key));
            assert!(!e.message.contains("87"));
        }
    }

    #[test]
    fn serde_errors_publish_only_recognized_paths_and_fixed_hints() {
        for (detail, key, code) in [
            (
                "messages[1].role: unknown variant `private`, expected one of `secret`",
                "messages[1].role",
                "invalid_parameter_value",
            ),
            (
                "stream: invalid type: string \"private\", expected a boolean at line 1 column 5",
                "stream",
                "invalid_parameter_type",
            ),
            (
                "tools[2].function: missing field `name` at line 1 column 4",
                "tools[2].function.name",
                "missing_required_parameter",
            ),
            (
                "data did not match any variant of untagged enum ChatCompletionRequestSystemMessageContent at line 1 column 200",
                "messages",
                "invalid_content",
            ),
        ] {
            let e = chat(&format!(
                "Failed to deserialize the JSON body into the target type: {detail}"
            ));
            assert_eq!(e.code, code);
            assert_eq!(e.param.as_deref(), Some(key));
            assert!(!e.message.contains("private") && !e.message.contains("secret"));
        }
    }

    #[test]
    fn structured_422_and_streaming_events_do_not_copy_inputs() {
        for (kind, key, code) in [
            ("extra_forbidden", "reasoning", "unsupported_parameter"),
            ("float_parsing", "top_p", "invalid_parameter_type"),
            ("less_than_equal", "temperature", "parameter_out_of_range"),
        ] {
            let data=json!({"detail":[{"loc":["body",key],"type":kind,"input":"private","msg":"private"}]}).to_string();
            let e = from_http_body(422, data.as_bytes(), Api::Chat, false).error;
            assert_eq!(e.status, 400);
            assert_eq!(e.code, code);
            assert_eq!(e.param.as_deref(), Some(key));
            assert!(!e.message.contains("private"));
        }
        let mut event = json!({"error":{"message":"Validation: Unsupported parameter(s): `reasoning`","code":400,"input":"private"}});
        sanitize_api_event(&mut event, Api::Chat);
        assert_eq!(event["error"]["param"], "reasoning");
        assert!(!event.to_string().contains("private"));
    }
}
