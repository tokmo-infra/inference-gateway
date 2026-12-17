//! Selection happens on the incoming controls. Commit the single override
//! only after all ordinary validation and model normalization have succeeded.
use crate::{
    config::{Binding, Target},
    models::Family,
    protocol::Api,
};
use http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingCanary {
    endpoints: Vec<String>,
    stage: Stage,
    cohort: Cohort,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Stage {
    ShortText,
    ExtendedText,
    All,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum Cohort {
    // Production rollout independent of caller identity and session headers.
    All,
    // Only for a separate listener receiving opt-in traffic.
    Isolated,
    Sessions { percent: u8 },
}

impl SamplingCanary {
    pub fn validate(&self, model: &str, b: &Binding) -> Result<(), String> {
        let family = Family::resolve(model, b.model_family.as_deref());
        let kimi = model == "kimi-k3.1-pro"
            && family == Family::Kimi
            && b.target == Target::Router
            && b.profile == "official-first-v1"
            && b.version == "621b730-72c0214"
            && !b.responses_echo_controls.unwrap_or(false);
        let ds = super::prepare::ds41_dynamo_options(model, b)
            && family == Family::DeepSeek
            && b.responses_echo_controls.unwrap_or(true);
        if !(b.protocol_compat() && (kimi || ds)) {
            return Err(format!(
                "unreviewed sampling profile or echo policy for {model}"
            ));
        }
        if self.endpoints.is_empty()
            || self.endpoints.iter().any(|e| {
                !matches!(e.as_str(), "chat/completions" | "responses" | "messages")
                    || !b.endpoints.contains(e)
            })
        {
            return Err("sampling_canary requires enabled generation endpoints".into());
        }
        if matches!(self.cohort, Cohort::Sessions { percent: 0 | 101.. }) {
            return Err("sampling_canary percent must be in 1..=100".into());
        }
        Ok(())
    }

    pub fn select(
        &self,
        body: &Value,
        bytes: usize,
        api: Api,
        headers: &HeaderMap,
        scope: super::BindingScope<'_>,
        binding: &Binding,
        plain_deployment: Option<&str>,
    ) -> bool {
        if api == Api::CountTokens
            || !self.endpoints.iter().any(|e| e == api.endpoint())
            || body
                .get("temperature")
                .is_some_and(|v| !v.as_f64().is_some_and(|t| (t - 0.1).abs() <= 1e-8))
            || body
                .get("top_p")
                .is_some_and(|v| !v.is_null() && !v.as_f64().is_some_and(|p| p > 0. && p <= 1.))
            || !self.matches_stage(body, bytes, api)
        {
            return false;
        }
        let percent = match self.cohort {
            Cohort::All | Cohort::Isolated => return true,
            Cohort::Sessions { percent } => percent,
        };
        let name = binding
            .session_affinity_header
            .as_deref()
            .unwrap_or("x-session-id");
        let Ok(Some(session)) = super::logical_session_key(headers, Some(name)) else {
            return false;
        };
        // Registered source-compatible relays intentionally use a fresh
        // request tenant on every call. Only sampling can reuse the logical
        // session across those relays. Cache, auth and history stay isolated.
        let (domain, tenant) = match plain_deployment {
            Some(deployment) => ("sampling/plain/v1", deployment),
            None => ("sampling/v1", scope.tenant),
        };
        let id = super::opaque_id(scope.key, domain, &[tenant, &binding.namespace, &session]);
        let bucket =
            u32::from_str_radix(&id[3..11], 16).expect("opaque id starts with v1. and hex") % 100;
        bucket < u32::from(percent)
    }

    fn matches_stage(&self, b: &Value, bytes: usize, api: Api) -> bool {
        if self.stage == Stage::All {
            return true;
        }
        if [
            "tools",
            "tool_choice",
            "functions",
            "function_call",
            "previous_response_id",
            "conversation",
            "previous_input_messages",
            "prompt",
        ]
        .iter()
        .any(|k| !b[*k].is_null())
        {
            return false;
        }
        let input = &b[if api == Api::Responses {
            "input"
        } else {
            "messages"
        }];
        let text = input.is_string()
            || input.as_array().is_some_and(|a| {
                a.len() == 1 && a[0]["role"] == "user" && a[0]["content"].is_string()
            });
        if !text || !(b["system"].is_null() || b["system"].is_string()) {
            return false;
        }
        self.stage == Stage::ExtendedText
            || (bytes <= 8192
                && [
                    &b["reasoning_effort"],
                    &b["reasoning"]["effort"],
                    &b["output_config"]["effort"],
                    &b["thinking"],
                    &b["chat_template_kwargs"],
                ]
                .iter()
                .all(|v| v.is_null() || matches!(v.as_str(), Some("none" | "low" | "minimal"))))
    }
}

pub fn apply(body: &mut Value, labels: &mut Vec<String>) {
    labels.retain(|label| !label.starts_with("force_sampling:temperature="));
    body["temperature"] = json!(0.1);
    labels.push("sampling:low-0.1".into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::BindingScope;
    use crate::protocol::responses::ResponseEcho;

    const MODEL: &str = "deepseek-v4.1-flash-1214";
    fn binding(stage: &str, percent: u8) -> Binding {
        serde_json::from_value(json!({
            "target":"dynamo-contract","profile":"performance-default-v1","model_family":"deepseek",
            "responses_history":"shim","measured_usage":true,"version":"20261214-t01","namespace":"ds41","endpoints":["responses","messages"],
            "sampling_canary":{"cohort":{"mode":"sessions","percent":percent},
                "stage":stage,"endpoints":["responses"]}
        }))
        .unwrap()
    }
    fn selected(b: &Binding, value: Value, id: Option<&str>, api: Api) -> bool {
        let mut h = HeaderMap::new();
        if let Some(id) = id {
            h.insert("x-session-id", id.parse().unwrap());
        }
        b.sampling_canary.as_ref().unwrap().select(
            &value,
            42,
            api,
            &h,
            BindingScope::new("t", b"key"),
            b,
            None,
        )
    }
    #[test]
    fn only_reviewed_model_and_echo_contract() {
        let mut b = binding("short_text", 1);
        b.validate(MODEL).unwrap();
        assert!(b.validate("deepseek-v4.1-flash-1017").is_err());
        b.responses_echo_controls = Some(false);
        assert!(b.validate(MODEL).is_err());
        for pct in [0, 101] {
            assert!(binding("all", pct).validate(MODEL).is_err());
        }
    }
    #[test]
    fn registered_plain_uses_the_session_and_never_the_request_nonce() {
        let b = binding("short_text", 5);
        let policy = b.sampling_canary.as_ref().unwrap();
        let select = |h: &HeaderMap, nonce: &str| {
            policy.select(
                &json!({"input":"hello"}),
                42,
                Api::Responses,
                h,
                BindingScope::new(nonce, b"stable"),
                &b,
                Some("deployment"),
            )
        };
        let mut h = HeaderMap::new();
        assert!(!select(&h, "first"));
        let mut count = 0;
        for i in 0..1000 {
            h.insert("x-session-id", i.to_string().parse().unwrap());
            let before = select(&h, "nonce-A");
            assert_eq!(before, select(&h, "nonce-B"));
            count += usize::from(before);
        }
        assert!((15..90).contains(&count));
        h.append("x-session-id", "duplicate".parse().unwrap());
        assert!(!select(&h, "other"));
    }

    #[test]
    fn native_controls_stay_authoritative() {
        let b = binding("all", 100);
        let check = |v| selected(&b, v, Some("stable"), Api::Responses);
        assert!(check(json!({})));
        assert!(check(
            json!({"temperature":0.10000000149011612,"reasoning":{"effort":"max"}})
        ));
        for t in [
            json!(null),
            json!(0),
            json!("0.1"),
            json!(true),
            json!(1),
            json!(0.7),
            json!(1.9),
            json!(0.100001),
        ] {
            assert!(!check(json!({"temperature":t})));
        }
        for p in [json!(0), json!("0"), json!(-1), json!(1.1)] {
            assert!(!check(json!({"top_p":p})));
        }
        for api in [Api::Messages, Api::Chat, Api::CountTokens] {
            assert!(!selected(&b, json!({}), Some("x"), api));
        }
    }
    #[test]
    fn full_rollout_includes_sessionless_and_complex_turns_after_control_checks() {
        let mut b = binding("all", 1);
        b.endpoints = vec![
            "chat/completions".into(),
            "responses".into(),
            "messages".into(),
        ];
        b.sampling_canary = Some(
            serde_json::from_value(json!({
                "endpoints": b.endpoints, "stage":"all", "cohort":{"mode":"all"}
            }))
            .unwrap(),
        );
        b.validate(MODEL).unwrap();
        for api in [Api::Chat, Api::Responses, Api::Messages] {
            for id in [None, Some("stable")] {
                for v in [
                    json!({}),
                    json!({"reasoning_effort":"high","tools":[{}],"seed":7,"top_p":0.9}),
                    json!({"thinking":{"type":"enabled"},"temperature":0.1}),
                    json!({"previous_response_id":"id","reasoning":{"effort":"max"}}),
                    json!({"input":[{"role":"user","content":[{"type":"input_image"}]}]}),
                ] {
                    assert!(selected(&b, v, id, api));
                }
                for v in [
                    json!({"temperature":1.0}),
                    json!({"temperature":null}),
                    json!({"temperature":0.7}),
                    json!({"temperature":0}),
                    json!({"top_p":0}),
                    json!({"top_p":0,"temperature":0.1}),
                ] {
                    assert!(!selected(&b, v, id, api));
                }
            }
        }
        assert!(!selected(&b, json!({}), None, Api::CountTokens));
        assert!(b.sampling_canary.as_ref().unwrap().select(
            &json!({"input":"a".repeat(9000)}),
            9012,
            Api::Responses,
            &HeaderMap::new(),
            BindingScope::new("t", b"key"),
            &b,
            Some("relay"),
        ));
    }
    #[test]
    fn staged_text_and_stable_sessions() {
        let b = binding("short_text", 100);
        assert!(!selected(
            &b,
            json!({"input":"hello"}),
            None,
            Api::Responses
        ));
        let check = |v| selected(&b, v, Some("id"), Api::Responses);
        assert!(check(json!({"input":"hi","seed":7})));
        assert!(!check(json!({"input":"hi","tools":[{}]})));
        assert!(!check(json!({"input":"hi","reasoning":{"effort":"max"}})));
        assert!(!check(json!({"input":"hi","previous_response_id":"id"})));
        assert!(!check(
            json!({"input":[{"role":"user","content":[{"type":"input_image"}]}]})
        ));
        let low = binding("short_text", 1);
        let high = binding("short_text", 5);
        let mut count = 0;
        for n in 0..1000 {
            let id = n.to_string();
            if selected(&low, json!({"input":"hi"}), Some(&id), Api::Responses) {
                count += 1;
                assert!(selected(
                    &low,
                    json!({"input":"other"}),
                    Some(&id),
                    Api::Responses
                ));
                assert!(selected(
                    &high,
                    json!({"input":"hi"}),
                    Some(&id),
                    Api::Responses
                ));
            }
        }
        assert!((1..40).contains(&count));
    }
    #[test]
    fn response_precision_does_not_mask_wrong_or_missing_metadata() {
        let mut echo = ResponseEcho::capture(&json!({}));
        let mut value = json!({"temperature":f64::from(0.1_f32)});
        echo.project(&mut value);
        assert_ne!(value["temperature"], 0.1);
        echo.canonical_low = true;
        echo.project(&mut value);
        assert_eq!(value["temperature"], 0.1);
        for mut value in [
            json!({}),
            json!({"temperature":1}),
            json!({"temperature":0.12}),
        ] {
            let expected = value.clone();
            echo.project(&mut value);
            assert_eq!(value, expected);
        }
        for temp in [0.0, 0.7, 1.9, f64::from(0.1_f32)] {
            let mut echo = ResponseEcho::capture(&json!({"temperature":temp}));
            echo.canonical_low = true;
            let mut value = json!({"temperature":1});
            echo.project(&mut value);
            assert_eq!(value["temperature"], temp);
        }
    }
}
