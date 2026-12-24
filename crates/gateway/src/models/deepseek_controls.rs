//! Flash sampling policy. A wholly unspecified control group uses the measured
//! low-temperature preset; explicit controls use official Flash semantics. Kept separate
//! from the frozen compat-v1 policy so rollout is an explicit binding change.
use crate::error::invalid;
use crate::{error::ApiError, protocol::Api};
use serde_json::{Map, Value, json};

pub const PROFILE: &str = "performance-default-v1";
const CONTROLS: &[&str] = &[
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
    "top_k",
    "min_p",
    "repetition_penalty",
    "seed",
    "thinking",
    "reasoning_effort",
    "thinking_token_budget",
];

fn object(body: &Map<String, Value>, key: &str) -> Result<Map<String, Value>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(v)) => Ok(v.clone()),
        _ => invalid(key, "Expected an object or null."),
    }
}
fn effort(v: Option<&Value>, key: &str) -> Result<Option<&'static str>, ApiError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_str() {
            Some("none") => Ok(Some("none")),
            Some("minimal" | "low") => Ok(Some("low")),
            Some("medium" | "high" | "xhigh") => Ok(Some("high")),
            Some("max" | "ultra") => Ok(Some("max")),
            _ => invalid(key, "Unsupported reasoning effort."),
        },
    }
}
// Some Chat clients mix Messages/Responses controls into a Chat request.
// Lift only equivalent options; never drop a requested output constraint.
pub(crate) fn chat_aliases(obj: &mut Map<String, Value>) -> Result<bool, ApiError> {
    let conflict = |path: &str, other: &str| {
        ApiError::bad_request(
            "conflicting_parameters",
            Some(path.into()),
            format!("{path} conflicts with {other}. Send one value or make them agree."),
        )
    };
    let mut changed = false;
    for parent in ["output_config", "reasoning"] {
        let Some(container) = obj.shift_remove(parent) else {
            continue;
        };
        changed = true;
        if container.is_null() {
            continue;
        }
        let Some(options) = container.as_object() else {
            return invalid(
                parent,
                "Expected an object. Use reasoning_effort for Chat Completions.",
            );
        };
        if let Some(key) = options
            .keys()
            .find(|k| k.as_str() != "effort" && !(parent == "reasoning" && k.as_str() == "enabled"))
        {
            let (field, hint) = match (parent, key.as_str()) {
                ("output_config", "format") => (
                    "output_config.format",
                    "Use response_format for Chat Completions.",
                ),
                ("reasoning", "summary") => (
                    "reasoning.summary",
                    "Use Responses for a reasoning summary.",
                ),
                ("reasoning", "exclude") => (
                    "reasoning.exclude",
                    "Remove reasoning.exclude. Chat cannot apply this output filter.",
                ),
                ("reasoning", "max_tokens") => (
                    "reasoning.max_tokens",
                    "Use thinking_token_budget for Chat Completions.",
                ),
                _ => (
                    parent,
                    "Use reasoning_effort for Chat Completions and remove unsupported options.",
                ),
            };
            return Err(ApiError::bad_request(
                "unsupported_parameter",
                Some(field.into()),
                format!("Unsupported option in {field}. {hint}"),
            ));
        }
        // DeepSeek Chat ignores the Responses-only reasoning.effort, even
        // alongside reasoning_effort. The enabled switch is independent.
        if parent == "output_config"
            && let Some(v) = options.get("effort").filter(|v| !v.is_null())
        {
            let path = "output_config.effort";
            if !v.is_string() {
                return invalid(path, "Expected a reasoning effort string.");
            }
            if let Some(old) = obj.get("reasoning_effort") {
                let same_grade = matches!((effort(Some(old), "reasoning_effort"), effort(Some(v), path)), (Ok(Some(a)), Ok(Some(b))) if a == b);
                if old != v && !same_grade {
                    return Err(conflict(path, "reasoning_effort"));
                }
            } else {
                obj.insert("reasoning_effort".into(), v.clone());
            }
        }
        if let Some(v) = options.get("enabled") {
            let enabled = v
                .as_bool()
                .ok_or_else(|| ApiError::invalid("reasoning.enabled", "Expected a boolean."))?;
            if let Some(mode) = obj
                .get("thinking")
                .and_then(|t| t.get("type"))
                .and_then(Value::as_str)
                && enabled != (mode != "disabled")
            {
                return Err(conflict("reasoning.enabled", "thinking.type"));
            }
            if obj.get("enable_thinking").is_some_and(|old| old != v) {
                return Err(conflict("reasoning.enabled", "enable_thinking"));
            }
            // Match enable_thinking: explicit mode takes precedence over a grade.
            obj.insert("enable_thinking".into(), Value::Bool(enabled));
        }
    }
    if let Some(budget) = obj.shift_remove("thinking_budget") {
        changed = true;
        if !budget.is_null() {
            if !budget.as_u64().is_some_and(|n| u32::try_from(n).is_ok()) {
                return invalid(
                    "thinking_budget",
                    "Expected an integer from 0 to 4294967295.",
                );
            }
            if obj
                .get("thinking_token_budget")
                .is_some_and(|v| !v.is_null() && v != &budget)
            {
                return Err(conflict("thinking_budget", "thinking_token_budget"));
            }
            obj.insert("thinking_token_budget".into(), budget);
        }
    }
    Ok(changed)
}

fn number(
    body: &Map<String, Value>,
    key: &str,
    low: f64,
    high: f64,
    exclusive: bool,
) -> Result<Option<f64>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite() && *n <= high && if exclusive { *n > low } else { *n >= low })
            .map(Some)
            .ok_or_else(|| {
                ApiError::invalid(key, "Sampling parameter is outside its supported range.")
            }),
    }
}

pub fn apply(body: &mut Value, api: Api) -> Result<&'static str, ApiError> {
    apply_profile(body, api, false)
}

pub fn apply_profile(
    body: &mut Value,
    api: Api,
    default_off: bool,
) -> Result<&'static str, ApiError> {
    if api == Api::CountTokens {
        return Ok("deepseek-count");
    }
    let obj = body
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("", "Request body must be an object."))?;
    if let Some(alias) = obj.remove("chat_template_args") {
        if obj.get("chat_template_kwargs").is_some_and(|v| v != &alias) {
            return invalid(
                "chat_template_args",
                "Conflicting template argument aliases.",
            );
        }
        obj.insert("chat_template_kwargs".into(), alias);
    }
    let temperature = number(obj, "temperature", 0., 2., false)?;
    let top_p = number(obj, "top_p", 0., 1., api == Api::Chat)?;
    for key in ["presence_penalty", "frequency_penalty"] {
        number(obj, key, -2., 2., false)?;
    }
    let mut kwargs = object(obj, "chat_template_kwargs")?;
    for key in ["thinking", "enable_thinking"] {
        if kwargs
            .get(key)
            .is_some_and(|v| !v.is_null() && !v.is_boolean())
        {
            return invalid(
                format!("chat_template_kwargs.{key}"),
                "Expected a boolean or null.",
            );
        }
    }
    let nested_effort = effort(
        kwargs.get("reasoning_effort"),
        "chat_template_kwargs.reasoning_effort",
    )?;
    let nested_mode = match kwargs.get("thinking_mode") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some("enabled" | "adaptive") => Some(true),
            Some("disabled") => Some(false),
            _ => {
                return invalid(
                    "chat_template_kwargs.thinking_mode",
                    "Unsupported thinking mode.",
                );
            }
        },
    };
    let container = match api {
        Api::Responses => "reasoning",
        Api::Messages => "output_config",
        _ => "",
    };
    let mut config = if container.is_empty() {
        Map::new()
    } else {
        object(obj, container)?
    };
    let public_effort = if api == Api::Chat {
        effort(obj.get("reasoning_effort"), "reasoning_effort")?
    } else {
        effort(config.get("effort"), &format!("{container}.effort"))?
    };
    let thinking = object(obj, "thinking")?;
    let explicit_mode = if obj.get("thinking").is_some_and(|v| !v.is_null()) {
        match thinking.get("type").and_then(Value::as_str) {
            Some("enabled") => Some(true),
            Some("disabled") => Some(false),
            Some("adaptive") if matches!(api, Api::Chat | Api::Messages) => Some(true),
            _ => {
                return invalid("thinking.type", "Unsupported thinking mode.");
            }
        }
    } else {
        None
    };
    // WorkBuddy sends this Chat switch alongside reasoning_effort. Treat it as
    // an explicit mode, before applying effort or the binding's default.
    let alias = if api == Api::Chat {
        obj.remove("enable_thinking")
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| ApiError::invalid("enable_thinking", "Expected a boolean."))
            })
            .transpose()?
    } else {
        None
    };
    if let Some(flag) = alias {
        for (param, other) in [
            ("thinking.type", explicit_mode),
            (
                "chat_template_kwargs.thinking",
                kwargs.get("thinking").and_then(Value::as_bool),
            ),
            (
                "chat_template_kwargs.enable_thinking",
                kwargs.get("enable_thinking").and_then(Value::as_bool),
            ),
            ("chat_template_kwargs.thinking_mode", nested_mode),
        ] {
            if other.is_some_and(|v| v != flag) {
                return Err(ApiError::bad_request(
                    "conflicting_parameters",
                    Some("enable_thinking".into()),
                    format!(
                        "enable_thinking conflicts with {param}. Send one thinking control or set both to the same mode."
                    ),
                ));
            }
        }
    }
    let explicit_mode = explicit_mode.or(alias);
    // null is deliberately not treated as omission. Chat effort:null retains
    // the deployed compatibility meaning (off); an explicit mode still wins.
    let chat_null = api == Api::Chat && obj.get("reasoning_effort").is_some_and(Value::is_null);
    let grade = public_effort.or(nested_effort).unwrap_or("high");
    let enabled = explicit_mode
        .or_else(|| {
            if chat_null {
                Some(false)
            } else {
                public_effort.map(|e| e != "none")
            }
        })
        .or_else(|| kwargs.get("thinking").and_then(Value::as_bool))
        .or_else(|| kwargs.get("enable_thinking").and_then(Value::as_bool))
        .or(nested_mode)
        .unwrap_or(grade != "none");
    // A present Responses reasoning object requests reasoning even without an effort.
    // Null and omission retain the binding default; explicit disable/none still wins.
    let responses_reasoning =
        api == Api::Responses && obj.get("reasoning").is_some_and(Value::is_object);
    let explicit = responses_reasoning
        || alias.is_some()
        || CONTROLS.iter().any(|k| obj.contains_key(*k))
        || config.contains_key("effort")
        || [
            "thinking",
            "enable_thinking",
            "reasoning_effort",
            "thinking_mode",
        ]
        .iter()
        .any(|k| kwargs.contains_key(*k));
    let default_disabled = default_off
        && !responses_reasoning
        && explicit_mode.is_none()
        && public_effort.is_none()
        && nested_effort.is_none()
        && nested_mode.is_none()
        && !chat_null
        && !["thinking", "enable_thinking"]
            .iter()
            .any(|k| kwargs.get(*k).is_some_and(Value::is_boolean))
        && !obj
            .get("thinking_token_budget")
            .is_some_and(|v| !v.is_null());
    if default_disabled {
        match api {
            Api::Chat | Api::Responses => {
                kwargs.insert("thinking".into(), json!(false));
                kwargs.insert("enable_thinking".into(), json!(false));
                obj.insert("chat_template_kwargs".into(), Value::Object(kwargs));
                if api == Api::Responses {
                    config.insert("effort".into(), json!("none"));
                    obj.insert(container.into(), Value::Object(config));
                }
            }
            Api::Messages => {
                obj.remove("top_k");
                obj.insert("thinking".into(), json!({"type":"disabled"}));
            }
            Api::CountTokens => unreachable!(),
        }
        if !explicit {
            obj.insert("temperature".into(), json!(0.1));
            obj.insert("top_p".into(), json!(1.));
        }
        return Ok("deepseek-default-thinking-off");
    }
    if !explicit {
        obj.insert("temperature".into(), json!(0.1));
        obj.insert("top_p".into(), json!(1.));
        return Ok("deepseek-performance-default");
    }
    let grade = if grade == "none" { "high" } else { grade };
    match api {
        Api::Chat | Api::Responses => {
            kwargs.remove("thinking_mode");
            kwargs.insert("thinking".into(), json!(enabled));
            kwargs.insert("enable_thinking".into(), json!(enabled));
            kwargs.remove("reasoning_effort");
            if enabled {
                kwargs.insert("reasoning_effort".into(), json!(grade));
            }
            obj.insert("chat_template_kwargs".into(), Value::Object(kwargs));
            obj.remove("thinking");
            if api == Api::Chat {
                obj.remove("reasoning_effort");
                if enabled {
                    obj.insert("reasoning_effort".into(), json!(grade));
                }
            } else {
                config.insert("effort".into(), json!(if enabled { grade } else { "none" }));
                obj.insert(container.into(), Value::Object(config));
            }
        }
        Api::Messages => {
            let mut thinking = thinking;
            // Official DeepSeek ignores budget_tokens. Native Anthropic enabled
            // requires a budget; adaptive enables the same model with no cap.
            thinking.remove("budget_tokens");
            thinking.insert(
                "type".into(),
                json!(if enabled { "adaptive" } else { "disabled" }),
            );
            obj.insert("thinking".into(), Value::Object(thinking));
            config.remove("effort");
            if enabled {
                config.insert("effort".into(), json!(grade));
            }
            obj.insert(container.into(), Value::Object(config));
            obj.remove("top_k"); // DeepSeek Messages accepts but ignores top_k.
        }
        Api::CountTokens => unreachable!(),
    }
    explicit_sampling(obj, enabled, temperature, top_p);
    Ok("deepseek-explicit-official")
}

fn explicit_sampling(
    obj: &mut Map<String, Value>,
    enabled: bool,
    temperature: Option<f64>,
    top_p: Option<f64>,
) {
    obj.insert(
        "temperature".into(),
        json!(if enabled {
            1.
        } else {
            temperature.unwrap_or(1.)
        }),
    );
    obj.insert(
        "top_p".into(),
        json!(if enabled {
            top_p.unwrap_or(1.).max(0.95)
        } else {
            1.
        }),
    );
    if enabled {
        obj.remove("presence_penalty");
        obj.remove("frequency_penalty");
    }
}

#[cfg(test)]
mod default_tests {
    use super::*;
    #[test]
    fn responses_reasoning_requests_override_only_the_binding_default() {
        for options in [
            json!({}),
            json!({"summary":"concise"}),
            json!({"mode":"standard"}),
            json!({"context":"current_turn"}),
        ] {
            let mut body = json!({"reasoning":options});
            apply_profile(&mut body, Api::Responses, true).unwrap();
            assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
            assert_eq!(body["reasoning"]["effort"], "high");
        }
        for mut body in [
            json!({}),
            json!({"reasoning":null}),
            json!({"reasoning":{"effort":"none"}}),
            json!({"reasoning":{},"thinking":{"type":"disabled"}}),
        ] {
            apply_profile(&mut body, Api::Responses, true).unwrap();
            assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        }
    }

    #[test]
    fn chat_switch_matches_explicit_mode_and_preserves_other_fields() {
        for flag in [true, false] {
            for effort in [None, Some("high")] {
                let mut a =
                    json!({"enable_thinking":flag,"chat_template_args":{"other":1},"tools":[]});
                if let Some(grade) = effort {
                    a["reasoning_effort"] = json!(grade);
                }
                let mut expected = a.clone();
                expected.as_object_mut().unwrap().remove("enable_thinking");
                expected["thinking"] = json!({"type":if flag { "enabled" } else { "disabled" }});
                apply_profile(&mut a, Api::Chat, true).unwrap();
                apply_profile(&mut expected, Api::Chat, true).unwrap();
                assert_eq!(a, expected);
                assert_eq!(a["chat_template_kwargs"]["thinking"], flag);
                assert_eq!(a["chat_template_kwargs"]["other"], 1);
            }
        }
    }

    #[test]
    fn chat_switch_validates_aliases() {
        for mut a in [
            json!({"enable_thinking":"false"}),
            json!({"enable_thinking":null}),
            json!({"enable_thinking":false,"chat_template_kwargs":{"thinking":true}}),
            json!({"enable_thinking":true,"thinking":{"type":"disabled"}}),
        ] {
            assert!(apply_profile(&mut a, Api::Chat, true).is_err());
        }
        let mut same = json!({"enable_thinking":false,"chat_template_kwargs":{"thinking":false}});
        apply_profile(&mut same, Api::Chat, true).unwrap();
        assert!(same.get("enable_thinking").is_none());
    }

    #[test]
    fn default_applies_only_to_unspecified_reasoning() {
        for api in [Api::Chat, Api::Responses, Api::Messages] {
            let mut plain = json!({"temperature":0.7,"chat_template_kwargs":{"other":1}});
            apply_profile(&mut plain, api, true).unwrap();
            assert_eq!(plain["temperature"], 0.7);
            assert_eq!(plain["chat_template_kwargs"]["other"], 1);
            if api == Api::Messages {
                assert_eq!(plain["thinking"]["type"], "disabled");
            } else {
                assert_eq!(plain["chat_template_kwargs"]["enable_thinking"], false);
                assert_eq!(plain["chat_template_kwargs"]["thinking"], false);
            }
            let mut on = json!({"thinking":{"type":"enabled"}});
            apply_profile(&mut on, api, true).unwrap();
            if api == Api::Messages {
                assert_eq!(on["thinking"]["type"], "adaptive");
            } else {
                assert_eq!(on["chat_template_kwargs"]["thinking"], true);
            }
        }
        for v in [
            json!({"reasoning_effort":"high"}),
            json!({"chat_template_args":{"enable_thinking":true}}),
            json!({"thinking_token_budget":100}),
        ] {
            let mut a = v.clone();
            let mut b = v;
            apply_profile(&mut a, Api::Chat, true).unwrap();
            apply(&mut b, Api::Chat).unwrap();
            assert_eq!(a, b);
        }
        let mut old = json!({});
        apply(&mut old, Api::Chat).unwrap();
        assert!(old.get("chat_template_kwargs").is_none());
    }
}
