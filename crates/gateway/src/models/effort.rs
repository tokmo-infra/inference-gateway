//! Gateway compatibility for explicit unsupported grades. Leave missing controls, malformed
//! parent containers and conflicts to the model adapter; never echo an arbitrary input value.
use super::{Family, deepseek_controls, glm};
use crate::error::invalid;
use crate::{
    config::rewrites::{Effort, ParameterPolicy},
    error::ApiError,
    protocol::Api,
};
use serde_json::{Map, Value};

// Only the template accepts the legacy thinking_effort alias. Public none and
// missing grades remain model-specific, as do conflict paths and messages.
pub(super) fn template_grade(
    kwargs: Option<&Map<String, Value>>,
    required: &str,
    conflict_at_key: bool,
) -> Result<Option<String>, ApiError> {
    let Some(kwargs) = kwargs else {
        return Ok(None);
    };
    for key in ["thinking", "enable_thinking"] {
        if kwargs.get(key).is_some_and(|v| v != true) {
            return invalid(format!("chat_template_kwargs.{key}"), required);
        }
    }
    let mut grade = None;
    for key in ["reasoning_effort", "thinking_effort"] {
        let Some(value) = kwargs.get(key) else {
            continue;
        };
        let path = || format!("chat_template_kwargs.{key}");
        let effort = value
            .as_str()
            .filter(|v| matches!(*v, "low" | "high" | "max"))
            .ok_or_else(|| ApiError::invalid(path(), "Expected low, high or max."))?;
        if grade.is_some_and(|old| old != effort) {
            return invalid(
                if conflict_at_key {
                    path()
                } else {
                    "chat_template_kwargs".into()
                },
                "Conflicting reasoning effort controls.",
            );
        }
        grade = Some(effort);
    }
    Ok(grade.map(str::to_owned))
}

pub(super) fn public_grade(
    obj: &mut Map<String, Value>,
    api: Api,
) -> Result<(&mut Map<String, Value>, &'static str, &'static str), ApiError> {
    let (name, path) = match api {
        Api::Chat => return Ok((obj, "reasoning_effort", "reasoning_effort")),
        Api::Responses => ("reasoning", "reasoning.effort"),
        _ => ("output_config", "output_config.effort"),
    };
    let parent = obj
        .entry(name)
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid(name, "Expected an object."))?;
    Ok((parent, "effort", path))
}

pub fn normalize(body: &mut Value, model: &str, family: Family, profile: &str, api: Api) -> bool {
    apply_policy(
        body,
        glm::supports(model),
        family,
        profile,
        api,
        &ParameterPolicy::default(),
        &mut vec![],
    )
    .unwrap_or(false)
}

pub(crate) fn apply_policy(
    body: &mut Value,
    supports_glm: bool,
    family: Family,
    profile: &str,
    api: Api,
    policy: &ParameterPolicy,
    labels: &mut Vec<String>,
) -> Result<bool, ApiError> {
    if api == Api::CountTokens {
        return Ok(false);
    }
    let ds = family == Family::DeepSeek;
    let k = family == Family::Kimi;
    let g = supports_glm && profile == "official-first-v1";
    let builtin = ds || k || g;
    if !builtin && policy.supported_efforts.is_empty() && policy.none_effort == Effort::Model {
        return Ok(false);
    }
    let mut mapped = false;
    let mut fallback = None;
    let mut canonical = |value: &mut Value, template: bool, field: &dyn Fn() -> String| {
        if !template && value == "none" && policy.none_effort != Effort::Model {
            let grade = policy
                .none_effort
                .grade()
                .ok_or_else(|| ApiError::invalid(field(), "Unsupported reasoning effort."))?;
            *value = Value::from(grade);
            mapped = true;
            return Ok(true);
        }
        if !builtin {
            if policy.unsupported_effort == Effort::Model
                || policy
                    .supported_efforts
                    .iter()
                    .any(|e| value.as_str() == Some(e.as_str()))
            {
                return Ok(false);
            }
        } else {
            let supported = match value.as_str() {
                Some("low" | "high" | "max") => true,
                Some("none") => ds || ((k || g) && !template && (api != Api::Messages || !k)),
                Some("medium" | "xhigh") => ds,
                Some("minimal") => {
                    ds && (api != Api::Messages
                        || template
                        || profile == deepseek_controls::PROFILE)
                }
                Some("ultra") => ds && profile == deepseek_controls::PROFILE,
                Some(s)
                    if ds
                        && !template
                        && api == Api::Chat
                        && profile != deepseek_controls::PROFILE =>
                {
                    s.eq_ignore_ascii_case("none")
                }
                _ => ds && value.is_null(), // Existing DS profiles define null separately from an unknown grade.
            };
            if supported {
                return Ok(false);
            }
        }
        if policy.unsupported_effort == Effort::Reject {
            return invalid(field(), "Unsupported reasoning effort.");
        }
        let grade = policy.unsupported_effort.grade().unwrap_or("max");
        fallback = Some(grade);
        *value = Value::from(grade);
        Ok(true)
    };
    let public = match api {
        Api::Chat => "/reasoning_effort",
        Api::Responses => "/reasoning/effort",
        Api::Messages => "/output_config/effort",
        Api::CountTokens => unreachable!(),
    };
    let mut changed = body
        .pointer_mut(public)
        .map(|v| canonical(v, false, &|| public[1..].replace('/', ".")))
        .transpose()?
        .unwrap_or(false);
    for key in ["reasoning_effort", "thinking_effort"] {
        if ds && key == "thinking_effort" {
            continue;
        }
        for group in ["chat_template_kwargs", "chat_template_args"] {
            if group == "chat_template_args" && !(ds && profile == deepseek_controls::PROFILE) {
                continue;
            }
            if let Some(v) = body.get_mut(group).and_then(|o| o.get_mut(key)) {
                changed |= canonical(v, true, &|| format!("{group}.{key}"))?;
            }
        }
    }
    if let Some(grade) = fallback {
        labels.push(format!("effort:unsupported->{grade}"));
    }
    if mapped {
        labels.push(format!(
            "effort:none->{}",
            policy.none_effort.grade().unwrap()
        ));
    }
    Ok(changed)
}
