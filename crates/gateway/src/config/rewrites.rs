//! Parameter compatibility is part of each immutable binding snapshot. No model names here.
use super::Binding;
use crate::error::invalid;
use crate::{
    error::ApiError,
    models::{self, Family},
    protocol::Api,
};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ParameterPolicy {
    pub background: Background,
    pub prompt: Prompt,
    pub sampling: BTreeMap<String, Sampling>,
    pub none_effort: Effort,
    pub unsupported_effort: Effort,
    pub supported_efforts: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Background {
    #[default]
    Model,
    Synchronous,
    Reject,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Prompt {
    #[default]
    Model,
    Ignore,
    Reject,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[default]
    Model,
    Low,
    High,
    Max,
    Reject,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sampling {
    Preserve,
    Replace(Number),
    Force(Number),
    Default(Number),
}

// Keep integer controls as JSON integers, including seeds beyond f64 precision.
fn sampling_validator(name: &str) -> Option<fn(&Number) -> bool> {
    match name {
        "temperature" => Some(|n| n.as_f64().is_some_and(|x| (0.0..=2.0).contains(&x))),
        "top_p" | "min_p" => Some(|n| n.as_f64().is_some_and(|x| (0.0..=1.0).contains(&x))),
        "frequency_penalty" | "presence_penalty" => {
            Some(|n| n.as_f64().is_some_and(|x| (-2.0..=2.0).contains(&x)))
        }
        "repetition_penalty" => Some(|n| n.as_f64().is_some_and(|x| x > 0.0)),
        "top_k" => Some(|n| {
            n.as_i64()
                .is_some_and(|x| (-1..=i64::from(i32::MAX)).contains(&x))
        }),
        "seed" => Some(Number::is_i64),
        _ => None,
    }
}

pub(crate) struct SamplingOverride<'a> {
    pub field: &'a str,
    pub value: Value,
    pub changed: bool,
}

impl ParameterPolicy {
    pub(crate) fn inline_enabled(&self) -> bool {
        self.background != Background::Model || self.prompt != Prompt::Model
    }
    pub(super) fn validate(&self, model: &str, b: &Binding) -> Result<(), String> {
        let policy_error = |why: &str| format!("parameter_policy for {model}: {why}");
        if self.inline_enabled() && !b.endpoints.iter().any(|e| e == "responses") {
            return Err(policy_error("inline controls require Responses"));
        }
        let family = b.family(model);
        for (field, rule) in &self.sampling {
            let valid = sampling_validator(field)
                .ok_or_else(|| policy_error(&format!("unsupported sampling field {field}")))?;
            if let Sampling::Replace(v) | Sampling::Default(v) | Sampling::Force(v) = rule {
                if !valid(v) {
                    return Err(policy_error(&format!("invalid sampling value for {field}")));
                }
                // The performance profile validates Chat top_p before normalization.
                if field == "top_p"
                    && v.as_f64() == Some(0.)
                    && family == Family::DeepSeek
                    && b.target != super::Target::Legacy
                    && b.profile == models::deepseek_controls::PROFILE
                    && b.endpoints.iter().any(|e| e == Api::Chat.endpoint())
                {
                    return Err(policy_error("DeepSeek performance Chat requires top_p > 0"));
                }
            }
            if field == "temperature"
                && (b.default_temperature.is_some() || b.sampling_canary.is_some())
            {
                return Err(policy_error("choose one temperature policy"));
            }
        }
        let generic = family == Family::Generic
            && !(b.contract(model).glm() && b.profile == "official-first-v1");
        if !self.supported_efforts.is_empty()
            && (!generic
                || self.supported_efforts.len() > 32
                || self.supported_efforts.iter().any(|v| {
                    v.is_empty()
                        || v.len() > 32
                        || !v
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                }))
        {
            return Err(policy_error(
                "supported_efforts requires a generic adapter and valid grades",
            ));
        }
        if generic {
            if self.unsupported_effort != Effort::Model && self.supported_efforts.is_empty() {
                return Err(policy_error(
                    "declare supported_efforts before choosing a fallback",
                ));
            }
            for grade in [self.none_effort.grade(), self.unsupported_effort.grade()]
                .into_iter()
                .flatten()
            {
                if !self.supported_efforts.is_empty()
                    && !self.supported_efforts.iter().any(|v| v == grade)
                {
                    return Err(policy_error("effort target is outside supported_efforts"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn prepare_sampling(
        &self,
        body: &mut Value,
        api: Api,
    ) -> Result<Vec<SamplingOverride<'_>>, ApiError> {
        let mut out = Vec::new();
        if api == Api::CountTokens {
            return Ok(out);
        }
        for (name, rule) in &self.sampling {
            if api == Api::Messages && !matches!(name.as_str(), "temperature" | "top_p" | "top_k") {
                continue;
            }
            let input = body.get(name);
            let value = match (rule, input) {
                (Sampling::Force(v), _)
                | (Sampling::Replace(v), Some(_))
                | (Sampling::Default(v), None) => Value::Number(v.clone()),
                (Sampling::Preserve | Sampling::Default(_), Some(v)) => {
                    let valid = sampling_validator(name).expect("validated sampling field");
                    if !v.is_null() && !v.as_number().is_some_and(valid) {
                        return invalid(name.clone(), "Invalid sampling value.");
                    }
                    v.clone()
                }
                _ => continue,
            };
            let changed = input != Some(&value);
            // Validate the forced value instead of the discarded client value. Keep
            // omissions absent until after the model selects its default profile.
            if changed && input.is_some() && matches!(rule, Sampling::Force(_)) {
                body[name] = value.clone();
            }
            out.push(SamplingOverride {
                field: name,
                value,
                changed,
            });
        }
        Ok(out)
    }
}

impl Effort {
    pub(crate) fn grade(self) -> Option<&'static str> {
        match self {
            Self::Low => Some("low"),
            Self::High => Some("high"),
            Self::Max => Some("max"),
            _ => None,
        }
    }
}
