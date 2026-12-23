//! Translate known rejections without returning backend prose or request values.
mod validation;
use regex::Regex;
use std::sync::LazyLock;
pub(crate) use validation::ClientFields;
use super::{Api, diagnostics, errors::Classified};
use crate::error::ApiError;
use serde_json::Value;

fn reject(code: &str, param: Option<String>, message: impl Into<String>) -> Classified {
    Classified {
        class: if code == "context_length_exceeded" {
            "context"
        } else {
            "param"
        },
        error: ApiError::bad_request(code, param, message),
    }
}

fn at(code: &str, param: &str, message: impl Into<String>) -> Classified {
    reject(code, Some(param.into()), message)
}

pattern!(
    EMPTY_NAME,
    r"^Function name at index ([0-9]{1,6}) cannot be empty$"
);
pattern!(
    LONG_NAME,
    r"^Function name at index ([0-9]{1,6}) exceeds ([0-9]{1,4}) character limit, got [0-9]{1,10} characters$"
);
pattern!(
    BAD_NAME,
    r#"(?s)^Function at index ([0-9]{1,6}) has an invalid name: ".{0,256}"[.] *[[:space:]]*Only a-z, A-Z, 0-9, underscores, and dashes are allowed[.]$"#
);
pattern!(
    BAD_SCHEMA,
    r#"(?s)^Function parameters at index ([0-9]{1,6}) for ".{0,128}" must be a JSON Schema object$"#
);
pattern!(
    OUTPUT_LIMIT,
    r"^Max( completion)? tokens must (?:not exceed ([0-9]{1,10}), got ([0-9]{1,10})|be greater than 0, got 0)$"
);
pattern!(
    PROMPT_LIMIT,
    concat!(
        r"^This model's maximum context length is ([0-9]{1,10}) tokens[.] However, your ",
        r"(?:prompt contains|messages resulted in) ([0-9]{1,10}) (?:input )?tokens(?:[,. ]|$)",
    )
);
pattern!(
    SERVER_TOOL,
    r#"^tools\[([0-9]{1,6})\]: server tool type ".{1,256}" is not supported$"#
);
pattern!(
    CONTENT_BLOCK,
    r#"^(messages\[[0-9]{1,6}\][.]content\[[0-9]{1,6}\]): content block type ".{1,256}" is not supported$"#
);

pattern!(
    TOOL_ARGUMENTS,
    r"^`(messages\[[0-9]{1,6}\]\.tool_calls\[[0-9]{1,6}\]\.function\.arguments)` must be a valid JSON object string(?:: |$)"
);

fn chat_error(text: &str) -> Option<Classified> {
    if text == "Unknown or duplicate tool result ID (parameter=tool_call_id)" {
        return Some(at("invalid_tool_call_id", "messages", "Each tool result must have a tool_call_id matching a preceding tool call. Send only one result for each call."));
    }
    if let Some(c) = TOOL_ARGUMENTS.captures(text) {
        return Some(at("invalid_tool_arguments", &c[1], "Tool call arguments in message history must be a string containing a valid JSON object."));
    }
    for (reason, field) in [("Messages array cannot be empty", "messages"), ("Stop sequences array cannot be empty", "stop")] {
        if text == reason {
            return Some(at("invalid_parameter", field, format!("{field} must not be an empty array.")));
        }
    }
    for (pattern, code, field, message) in [
        (
            &*EMPTY_NAME,
            "invalid_tool_name",
            "name",
            "Function name must be a non-empty string.",
        ),
        (
            &*BAD_NAME,
            "invalid_tool_name",
            "name",
            "Function name may only contain ASCII letters, digits, underscores, and hyphens.",
        ),
        (&*LONG_NAME, "invalid_tool_name", "name", ""),
        (
            &*BAD_SCHEMA,
            "invalid_tool_schema",
            "parameters",
            "Function parameters must be a JSON Schema object.",
        ),
    ] {
        if let Some(c) = pattern.captures(text) {
            let index: u32 = c[1].parse().ok()?;
            let message = if let Some(limit) = c.get(2) {
                format!(
                    "Function name must be at most {} characters for this model route.",
                    limit.as_str().parse::<u32>().ok()?
                )
            } else {
                message.into()
            };
            return Some(at(
                code,
                &format!("tools[{index}].function.{field}"),
                message,
            ));
        }
    }
    if text == r#"tool_choice is "required" but tools is empty"# {
        return Some(at(
            "invalid_tool_choice",
            "tool_choice",
            "A required tool choice needs at least one tool in tools.",
        ));
    }
    if text.starts_with(r#"tool named ""#)
        && text.ends_with(r#"" in tool_choice is not present in tools"#)
    {
        return Some(at(
            "invalid_tool_choice",
            "tool_choice",
            "The selected tool must be defined in tools.",
        ));
    }
    None
}

fn output_limit(api: Api, text: &str) -> Option<Classified> {
    let c = OUTPUT_LIMIT.captures(text)?;
    let field = match api {
        Api::Responses => "max_output_tokens",
        Api::Chat if c.get(1).is_some() => "max_completion_tokens",
        Api::Chat | Api::Messages => "max_tokens",
        Api::CountTokens => return None,
    };
    let message = if let Some(limit) = c.get(2) {
        let limit: u32 = limit.as_str().parse().ok()?;
        let actual: u32 = c[3].parse().ok()?;
        if limit == 0 || actual <= limit {
            return None;
        }
        format!("{field} must be at most {limit}; received {actual} (over the limit by {}).", actual - limit)
    } else {
        format!("{field} must be greater than 0.")
    };
    Some(at("max_tokens_out_of_range", field, message))
}

// The same public rejection may arrive before headers or inside an SSE
// error event. Forward the original reason verbatim only for closed forms:
// engine diagnostics can otherwise include prompts, credentials or hostnames.
fn messages_reason(body: Option<&Value>, text: &str) -> Option<Classified> {
    static ISSUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:at least one message is required|",
            r"(?:field )?(?:is required|required|must be (?:a |an )?(?:string(?: or null)?|object|array|integer|boolean)|cannot be empty)|",
            r"(?:expected|Expected) (?:a |an )?(?:string(?: or null)?|object|array|integer|boolean)|",
            r"(?:missing|required) field \x60[a-z_]{1,40}\x60|",
            r"(?:must be|should be) (?:greater than|less than|at least|at most) [0-9]{1,10})[.]?$"
        )).unwrap()
    });
    static CONTENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^Failed to deserialize the JSON body into the target type: ",
            r"data did not match any variant of untagged enum AnthropicMessageContent",
            r"(?: at line [0-9]{1,10} column [0-9]{1,12})?$"
        )).unwrap()
    });
    if CONTENT.is_match(text) {
        return Some(at("invalid_request_schema", "messages", text));
    }
    let source = body?;
    let error = source.get("error").unwrap_or(source);
    if error["type"] != "invalid_request_error" {
        return None;
    }
    let param = error.get("param").filter(|p| !p.is_null());
    let (name, reason) = match text.split_once(": ") {
        Some((name, reason)) if param.is_none_or(|p| p == name) => (name, reason),
        None => (param?.as_str()?, text),
        _ => return None,
    };
    let path = diagnostics::public_path(name, Api::Messages)?;
    if !ISSUE.is_match(reason) {
        return None;
    }
    if let Some((_, tail)) = reason.split_once('\x60') {
        let field = tail.split_once('\x60')?.0;
        diagnostics::public_path(&format!("{path}.{field}"), Api::Messages)?;
    }
    Some(at("invalid_request_schema", &path, text))
}

pub(super) fn classify(api: Api, body: Option<&Value>, text: &str, fields: &ClientFields) -> Option<Classified> {
    if api == Api::Messages && text.len() <= 1024
        && let Some(reason) = messages_reason(body, text)
    {
        return Some(reason);
    }
    if let Some(error) = body.and_then(|b| structured_error(api, b, fields)) {
        return Some(error);
    }
    if text.len() > 4096 {
        return None;
    }
    let text = text.trim();
    let text = text.strip_prefix("Validation: ").unwrap_or(text);
    if let Some(error) = validation::classify(api, text, fields) {
        return Some(error);
    }
    if let Some(error) = output_limit(api, text) {
        return Some(error);
    }
    if api == Api::Chat
        && let Some(error) = chat_error(text)
    {
        return Some(error);
    }
    if let Some(c) = PROMPT_LIMIT.captures(text) {
        return context_error(api, c[1].parse().ok()?, Some(c[2].parse().ok()?), true);
    }
    if body.is_some_and(|b| b["error"]["code"] == "context_length_exceeded" || b["code"] == "context_length_exceeded") {
        let field = if api == Api::Responses { "input" } else { "messages" };
        // Match the original fallback for an unqualified Chat error event.
        // Richer token counts (above) and other protocols keep their own text.
        let message = if api == Api::Chat {
            super::errors::CONTEXT
        } else {
            "The request exceeds the model's context limit. Shorten the input or reduce the requested output length."
        };
        return Some(at("context_length_exceeded", field, message));
    }
    if matches!(api, Api::Messages | Api::CountTokens) {
        if let Some(c) = SERVER_TOOL.captures(text) {
            let index: u32 = c[1].parse().ok()?;
            return Some(at(
                "unsupported_tool_type",
                &format!("tools[{index}].type"),
                "This endpoint does not support the selected server tool type. Use a client tool with name and input_schema, or remove this tool.",
            ));
        }
        if let Some(c) = CONTENT_BLOCK.captures(text) {
            return Some(at(
                "unsupported_content_type",
                &format!("{}.type", &c[1]),
                "This model route does not support this message content block type. Remove the block or use a supported type.",
            ));
        }
    }
    if api == Api::Responses
        && matches!(
            text,
            "Failed to convert responses request: File input content is not yet supported"
                | "Failed to convert responses request: File function call output content is not yet supported"
        )
    {
        return Some(at(
            "unsupported_content_type",
            "input",
            "This model route does not support file content in input. Remove the file block or choose a route that supports it.",
        ));
    }
    if let Some(detail) =
        text.strip_prefix("Failed to deserialize the JSON body into the target type: ")
    {
        return Some(schema_error(api, detail, fields));
    }
    None
}

fn context_error(api: Api, limit: u64, actual: Option<u64>, input_only: bool) -> Option<Classified> {
    if limit == 0 || actual.is_some_and(|n| n < limit) {
        return None;
    }
    let field = if api == Api::Responses {
        "input"
    } else {
        "messages"
    };
    let message = match actual {
        Some(n) if input_only && n > limit => format!(
            "The input contains {n} tokens, exceeding the model's context limit of {limit} tokens by {}. Shorten the input and leave room for the output.",
            n - limit
        ),
        Some(n) if n > limit => format!(
            "The request requires {n} tokens, exceeding the model's context limit of {limit} tokens by {}. Shorten the input or reduce the requested output length.",
            n - limit
        ),
        Some(n) => format!(
            "The request requires {n} tokens. The model's context limit is {limit} tokens. Shorten the input or reduce the requested output length."
        ),
        None => format!(
            "The request exceeds the model's context limit of {limit} tokens. Shorten the input or reduce the requested output length."
        ),
    };
    Some(at("context_length_exceeded", field, message))
}

fn structured_error(api: Api, body: &Value, fields: &ClientFields) -> Option<Classified> {
    // Dynamo's structured public details can survive a generic "Invalid request".
    let details = body
        .get("error")
        .and_then(|e| e.get("details"))
        .or_else(|| body.get("details"));
    if let Some(d) = details.filter(|d| d["type"] == "context_length") {
        let actual = match d.get("actual") {
            None | Some(Value::Null) => None,
            Some(n) => Some(n.as_u64()?),
        };
        // Some backends count the requested output in 'actual'. Only describe
        // that number as input when the backend explicitly confirms it.
        let input_only = actual.is_some() && d["input_tokens"].as_u64() == actual;
        return context_error(api, d["limit"].as_u64()?, actual, input_only);
    }
    let error = body.get("error").filter(|e| e.is_object()).unwrap_or(body);
    let code = error["code"].as_str();
    if matches!(code, Some("unsupported_parameter" | "unknown_parameter"))
        && let Some(key) = error["param"].as_str().filter(|s| !s.contains(['.', '[']))
    {
        return Some(validation::extra(api, key, fields));
    }
    if let Some(path) = error["param"].as_str().and_then(|s| diagnostics::public_path(s, api)) {
        let reason = match code {
            Some("missing_required_parameter" | "missing_required_field") =>
                Some(("missing_required_parameter", "is required. Provide this field.")),
            Some("unsupported_parameter" | "unknown_parameter") =>
                Some(("unsupported_parameter", "is not supported. Remove this field.")),
            Some("invalid_parameter_type" | "invalid_type") =>
                Some(("invalid_parameter_type", "has an invalid type. Check the expected JSON type.")),
            Some("parameter_out_of_range") =>
                Some(("parameter_out_of_range", "is outside the allowed range.")),
            _ => None,
        };
        if let Some((code, message)) = reason {
            return Some(at(code, &path, format!("{path} {message}")));
        }
    }
    let detail = body["detail"]
        .as_array()
        .filter(|v| v.len() == 1)?
        .first()?;
    if matches!(detail["type"].as_str(), Some("extra_forbidden" | "value_error.extra"))
        && let Some(loc) = detail["loc"].as_array()
        && let [key] = (if loc.first().and_then(Value::as_str) == Some("body") { &loc[1..] } else { &loc[..] })
    {
        return Some(validation::extra(api, key.as_str()?, fields));
    }
    let path = diagnostics::detail_parameter(body, api)?;
    let (code, message) = match detail["type"].as_str()? {
        "missing" | "value_error.missing" => (
            "missing_required_parameter",
            "Provide this required parameter.",
        ),
        "extra_forbidden" | "value_error.extra" => ("unsupported_parameter", "Remove this unsupported field."),
        "literal_error" | "enum" | "type_error.enum" => ("invalid_parameter_value", "Check the allowed values for this field."),
        "greater_than" | "greater_than_equal" | "less_than" | "less_than_equal" => ("parameter_out_of_range", "Value outside the supported range."),
        "float_type" | "float_parsing" | "type_error.float" => ("invalid_parameter_type", "Expected a number."),
        "string_type" | "type_error.str" => ("invalid_parameter_type", "Expected a string."),
        "int_type" | "int_parsing" | "type_error.integer" => {
            ("invalid_parameter_type", "Expected an integer.")
        }
        "bool_type" | "bool_parsing" | "type_error.bool" => {
            ("invalid_parameter_type", "Expected a boolean.")
        }
        "list_type" | "type_error.list" => ("invalid_parameter_type", "Expected an array."),
        "dict_type" | "type_error.dict" => ("invalid_parameter_type", "Expected an object."),
        _ => return None,
    };
    Some(at(code, &path, message))
}

fn schema_error(api: Api, detail: &str, fields: &ClientFields) -> Classified {
    let (head, tail) = detail.split_once(": ").unwrap_or(("", detail));
    let path = diagnostics::public_path(head, api);
    let rest = if path.is_some() { tail } else { detail };
    if api == Api::Chat && path.as_deref() == Some("tool_choice") {
        return reject(
            "invalid_tool_choice",
            path,
            validation::CHAT_TOOL_CHOICE,
        );
    }
    if api == Api::Chat && rest.starts_with("invalid user message content:") {
        let path = path
            .as_ref()
            .and_then(|p| diagnostics::public_path(&format!("{p}.content"), api))
            .or(path)
            .or_else(|| Some("messages".into()));
        return reject(
            "invalid_content",
            path,
            "User message content must be a string or an array of supported content blocks. Check each block's type and required fields.",
        );
    }
    if let Some(error) = validation::schema(api, path.as_deref(), rest, fields) {
        return error;
    }
    // Serde may quote a field name. Publish it only if it is on the public schema.
    if let Some(field) = rest.strip_prefix("missing field ").and_then(|s| {
        s.strip_prefix('\x60')
            .and_then(|s| s.split_once('\x60'))
            .map(|(field, _)| field)
    }) {
        let full = path
            .as_ref()
            .map_or_else(|| field.to_owned(), |p| format!("{p}.{field}"));
        if let Some(full) = diagnostics::public_path(&full, api) {
            return at(
                "missing_required_parameter",
                &full,
                "Provide this required parameter.",
            );
        }
    }
    let message = if path.is_some() {
        "This value does not match the request schema. Check the field's type and required fields."
    } else {
        "The JSON body does not match this endpoint's request schema. Check field names, types, and required fields."
    };
    reject("invalid_request_schema", path, message)
}
