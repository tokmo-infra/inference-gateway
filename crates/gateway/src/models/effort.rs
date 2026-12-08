//! Gateway compatibility for explicit unsupported grades. Leave missing controls, malformed
//! parent containers and conflicts to the model adapter; never echo an arbitrary input value.
use super::{Family, deepseek_controls, glm};
use crate::protocol::Api;
use serde_json::Value;

pub fn normalize(body: &mut Value, model: &str, family: Family, profile: &str, api: Api) -> bool {
    if api == Api::CountTokens {
        return false;
    }
    let ds = family == Family::DeepSeek;
    let k = family == Family::Kimi;
    let g = glm::supports(model) && profile == "official-first-v1";
    if !(ds || k || g) {
        return false;
    }
    let canonical = |value: &mut Value, template: bool| {
        let supported = match value.as_str() {
            Some("low" | "high" | "max") => true,
            Some("none") => ds || ((k || g) && !template && (api != Api::Messages || !k)),
            Some("medium" | "xhigh") => ds,
            Some("minimal") => {
                ds && (api != Api::Messages || template || profile == deepseek_controls::PROFILE)
            }
            Some("ultra") => ds && profile == deepseek_controls::PROFILE,
            Some(s)
                if ds && !template && api == Api::Chat && profile != deepseek_controls::PROFILE =>
            {
                s.eq_ignore_ascii_case("none")
            }
            _ => ds && value.is_null(), // Existing DS profiles define null separately from an unknown grade.
        };
        if !supported {
            *value = Value::String("max".into());
        }
        !supported
    };
    let public = match api {
        Api::Chat => "/reasoning_effort",
        Api::Responses => "/reasoning/effort",
        Api::Messages => "/output_config/effort",
        Api::CountTokens => unreachable!(),
    };
    let mut changed = body
        .pointer_mut(public)
        .is_some_and(|v| canonical(v, false));
    for key in ["reasoning_effort", "thinking_effort"] {
        if ds && key == "thinking_effort" {
            continue;
        }
        for group in ["chat_template_kwargs", "chat_template_args"] {
            if group == "chat_template_args" && !(ds && profile == deepseek_controls::PROFILE) {
                continue;
            }
            if let Some(v) = body.get_mut(group).and_then(|o| o.get_mut(key)) {
                changed |= canonical(v, true);
            }
        }
    }
    changed
}
