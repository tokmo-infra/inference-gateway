use serde_json::{Value, json};
use tokmo_gateway::{
    models::{Family, deepseek_controls, effort, glm, kimi},
    protocol::Api,
};

#[test]
fn explicit_unsupported_values_reach_each_models_canonical_wire_policy() {
    for api in [Api::Chat, Api::Responses, Api::Messages] {
        for (model, family, profile) in [
            ("kimi-k3.1-pro", Family::Kimi, "official-first-v1"),
            ("glm-5.3-flash", Family::Generic, "official-first-v1"),
            ("glm-5.3", Family::Generic, "official-first-v1"),
            (
                "deepseek-v4.1-flash-1017",
                Family::DeepSeek,
                deepseek_controls::PROFILE,
            ),
        ] {
            for value in [
                json!("typo"),
                json!(""),
                json!(123),
                json!(true),
                json!([]),
                json!({}),
                Value::Null,
                json!("medium"),
                json!("xhigh"),
                json!("none"),
                json!("low"),
                json!("high"),
                json!("max"),
            ] {
                let (mut body, field) = match api {
                    Api::Chat => (json!({"reasoning_effort":value}), "/reasoning_effort"),
                    Api::Responses => (json!({"reasoning":{"effort":value}}), "/reasoning/effort"),
                    _ => (
                        json!({"output_config":{"effort":value}}),
                        "/output_config/effort",
                    ),
                };
                body["model"] = json!(model);
                let changed = effort::normalize(&mut body, model, family, profile, api);
                let ds = family == Family::DeepSeek;
                let accepted = matches!(value.as_str(), Some("low" | "high" | "max"))
                    || ds
                        && (value.is_null()
                            || matches!(value.as_str(), Some("medium" | "xhigh" | "none")))
                    || glm::supports(model) && value == "none"
                    || family == Family::Kimi && api != Api::Messages && value == "none";
                assert_eq!(changed, !accepted);
                assert!(!effort::normalize(&mut body, model, family, profile, api));
                if ds {
                    deepseek_controls::apply(&mut body, api).unwrap();
                } else if family == Family::Kimi {
                    kimi::apply(&mut body, api, None).unwrap();
                } else {
                    glm::apply(&mut body, api).unwrap();
                }
                if !accepted {
                    assert_eq!(body.pointer(field), Some(&json!("max")), "{api:?} {model}");
                }
                if glm::supports(model) && value == "none" {
                    assert_eq!(body["chat_template_kwargs"]["reasoning_effort"], "low");
                }
            }
            let mut empty = json!({});
            assert!(!effort::normalize(&mut empty, model, family, profile, api));
            assert_eq!(empty, json!({}));
        }
    }
}
