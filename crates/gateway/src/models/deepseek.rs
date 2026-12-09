//! Public DeepSeek controls, preserving the established precedence and errors.
use crate::{error::ApiError, protocol::Api};
use serde_json::{Map, Value, json};

const OPENAI_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
const MESSAGES_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

/// Translate the beta assistant prefix to the Dynamo Chat continuation flags.
pub fn prepare_beta_prefix(body: &mut Value) -> Result<bool, ApiError> {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(false); // The backend validates the ordinary Chat request.
    };
    let last = messages.len().saturating_sub(1);
    let mut continuation = false;
    for (i, message) in messages.iter_mut().enumerate() {
        let Some(flag) = message.as_object_mut().and_then(|obj| obj.remove("prefix")) else {
            continue;
        };
        if flag == false || flag.is_null() {
            continue;
        }
        if flag != true
            || i != last
            || message["role"] != "assistant"
            || !message["content"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(ApiError::invalid(
                format!("messages[{i}].prefix"),
                "A prefix requires the final assistant message to contain text.",
            ));
        }
        continuation = true;
    }
    if continuation {
        for (key, required) in [
            ("add_generation_prompt", false),
            ("continue_final_message", true),
        ] {
            if !body[key].is_null() && body[key] != required {
                return Err(ApiError::invalid(
                    key,
                    "Conflicts with the assistant prefix.",
                ));
            }
            body[key] = json!(required);
        }
    }
    Ok(continuation)
}

/// Accept an unchanged returned assistant message containing both aliases.
/// The backend deserializer accepts either spelling, but rejects duplicates.
pub fn normalize_reasoning_alias(body: &mut Value, api: Api) -> Result<(), ApiError> {
    if api != Api::Chat {
        return Ok(());
    }
    if let Some(messages) = body["messages"].as_array_mut() {
        for (index, message) in messages.iter_mut().enumerate() {
            if message["role"] != "assistant" {
                continue;
            }
            let Some(obj) = message.as_object_mut() else {
                continue;
            };
            if let (Some(alias), Some(canonical)) =
                (obj.get("reasoning"), obj.get("reasoning_content"))
            {
                if !alias.is_null() && !canonical.is_null() && alias != canonical {
                    return Err(ApiError::invalid(
                        format!("messages[{index}].reasoning"),
                        "Conflicting reasoning fields.",
                    ));
                }
                if canonical.is_null() {
                    obj.insert("reasoning_content".into(), alias.clone());
                }
                obj.remove("reasoning");
            }
        }
    }
    Ok(())
}

fn object(value: Option<&Value>) -> Option<Map<String, Value>> {
    match value {
        None | Some(Value::Null) => Some(Map::new()),
        Some(Value::Object(v)) => Some(v.clone()),
        _ => None,
    }
}
fn value<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a Value {
    obj.get(key).unwrap_or(&Value::Null)
}
fn effort_valid(value: &Value, allowed: &[&str]) -> bool {
    value.is_null() || value.as_str().is_some_and(|s| allowed.contains(&s))
}
fn template_thinking(kwargs: &Map<String, Value>, public: &Value) -> bool {
    let effort = if public.is_null() {
        value(kwargs, "reasoning_effort")
    } else {
        public
    };
    if effort.as_str() == Some("none") {
        return false;
    }
    let thinking = value(kwargs, "thinking");
    let enabled = value(kwargs, "enable_thinking");
    thinking == &Value::Bool(true)
        || if enabled.is_null() {
            !effort.is_null() || thinking.is_null()
        } else {
            enabled == &Value::Bool(true)
        }
}

pub fn apply(body: &mut Value, api: Api) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if api == Api::CountTokens {
        return;
    }
    let temperature = value(obj, "temperature");
    let limit = if api == Api::Messages { 1. } else { 2. };
    if !temperature.is_null()
        && !temperature
            .as_f64()
            .is_some_and(|v| v.is_finite() && v >= 0. && v <= limit)
    {
        return;
    }
    let Some(mut kwargs) = object(obj.get("chat_template_kwargs")) else {
        return;
    };
    if ["thinking", "enable_thinking"]
        .iter()
        .any(|k| !value(&kwargs, k).is_null() && !value(&kwargs, k).is_boolean())
        || !effort_valid(value(&kwargs, "reasoning_effort"), OPENAI_EFFORTS)
    {
        return;
    }
    let thinking = match api {
        Api::Chat => {
            let mut effort = value(obj, "reasoning_effort").clone();
            let public_thinking = value(obj, "thinking").clone();
            let none_effort = obj.contains_key("reasoning_effort")
                && (effort.is_null()
                    || effort
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("none")));
            if !none_effort && !effort_valid(&effort, OPENAI_EFFORTS) {
                return;
            }
            if !public_thinking.is_null() {
                let Some(mode) = public_thinking.as_object() else {
                    return;
                };
                if mode.len() != 1
                    || !matches!(
                        mode.get("type").and_then(Value::as_str),
                        Some("enabled" | "disabled")
                    )
                {
                    return;
                }
                let enabled = mode["type"] == "enabled";
                obj.remove("thinking");
                kwargs.insert("thinking".into(), json!(enabled));
                kwargs.insert("enable_thinking".into(), json!(enabled));
                if !enabled || value(&kwargs, "reasoning_effort") == "none" {
                    kwargs.remove("reasoning_effort");
                }
                obj.insert("chat_template_kwargs".into(), Value::Object(kwargs));
                if !enabled || none_effort {
                    obj.remove("reasoning_effort");
                }
                obj.entry("top_p").or_insert(json!(0.95));
                obj.entry("temperature").or_insert(json!(1.0));
                enabled
            } else if none_effort && obj.get("chat_template_kwargs").is_some_and(Value::is_null) {
                effort.is_null()
            } else {
                if none_effort {
                    kwargs.insert("enable_thinking".into(), json!(false));
                    obj.insert("chat_template_kwargs".into(), Value::Object(kwargs.clone()));
                    obj.remove("reasoning_effort");
                    effort = Value::Null;
                }
                obj.entry("top_p").or_insert(json!(0.95));
                obj.entry("temperature").or_insert(json!(1.0));
                if !effort.is_null() {
                    true
                } else {
                    let flag = if value(&kwargs, "thinking").is_null() {
                        value(&kwargs, "enable_thinking")
                    } else {
                        value(&kwargs, "thinking")
                    };
                    flag != &Value::Bool(false) && value(&kwargs, "reasoning_effort") != "none"
                }
            }
        }
        Api::Responses => {
            let Some(reasoning) = object(obj.get("reasoning")) else {
                return;
            };
            let effort = value(&reasoning, "effort");
            if !effort_valid(effort, OPENAI_EFFORTS) {
                return;
            }
            template_thinking(&kwargs, effort)
        }
        Api::Messages => {
            let Some(mut config) = object(obj.get("output_config")) else {
                return;
            };
            let Some(thinking) = object(obj.get("thinking")) else {
                return;
            };
            let mut effort = value(&config, "effort").clone();
            if !effort_valid(&effort, MESSAGES_EFFORTS) {
                return;
            }
            let mut mode = value(&thinking, "type").clone();
            if !value(obj, "thinking").is_null() {
                if !matches!(mode.as_str(), Some("enabled" | "disabled" | "adaptive")) {
                    return;
                }
                if mode == "enabled" {
                    let budget = value(&thinking, "budget_tokens");
                    if !budget.is_i64() && !budget.is_u64() {
                        return;
                    }
                    let Some(budget) = budget.as_u64() else {
                        return;
                    };
                    if budget < 1024
                        || value(obj, "max_tokens")
                            .as_u64()
                            .is_some_and(|m| budget >= m)
                        || value(obj, "max_tokens").as_i64().is_some_and(|m| m < 0)
                    {
                        return;
                    }
                }
                if !value(&thinking, "display").is_null()
                    && !matches!(
                        value(&thinking, "display").as_str(),
                        Some("summarized" | "omitted" | "updates")
                    )
                {
                    return;
                }
            }
            if effort == "none" {
                config.remove("effort");
                obj.insert("output_config".into(), Value::Object(config));
                effort = Value::Null;
                if value(obj, "thinking").is_null() {
                    obj.insert("thinking".into(), json!({"type":"disabled"}));
                    mode = json!("disabled");
                }
            }
            mode != "disabled" && template_thinking(&kwargs, &effort)
        }
        Api::CountTokens => false,
    };
    if thinking {
        obj.insert("temperature".into(), json!(1.0));
    }
}
