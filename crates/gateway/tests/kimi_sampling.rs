use serde_json::{Value, json};
use tokmo_gateway::{models::kimi, protocol::Api};

#[test]
fn fixed_sampling_preserves_deployed_client_compatibility() {
    for api in [Api::Chat, Api::Responses, Api::Messages] {
        let mut fixed = json!({"temperature": 1.0, "top_p": 0.95});
        if api != Api::Messages {
            fixed["frequency_penalty"] = json!(0);
            fixed["presence_penalty"] = json!(0);
        }
        if api == Api::Chat {
            fixed["n"] = json!(1);
        }
        for value in [
            json!(0.2),
            Value::Null,
            json!(true),
            json!("legacy"),
            json!({"legacy": true}),
        ] {
            let mut body = json!({"model": "kimi-k3.1-pro"});
            for key in fixed.as_object().unwrap().keys() {
                body[key] = value.clone();
            }
            let rewrites = kimi::apply(&mut body, api, None).unwrap();
            for (key, expected) in fixed.as_object().unwrap() {
                assert_eq!(&body[key], expected, "{api:?} {key}");
            }
            assert!(rewrites.iter().all(|label| !label.contains("legacy")));
            // Applying the adapter twice must not change the request again.
            let normalized = body.clone();
            assert!(kimi::apply(&mut body, api, None).unwrap().is_empty());
            assert_eq!(body, normalized);
        }
        let mut omitted = json!({"model": "kimi-k3.1-pro"});
        kimi::apply(&mut omitted, api, None).unwrap();
        for key in fixed.as_object().unwrap().keys() {
            assert!(omitted.get(key).is_none(), "{api:?} inserted {key}");
        }
    }
}

#[test]
fn sampling_compatibility_does_not_hide_unrelated_invalid_controls() {
    let mut body = json!({"model":"kimi-k3.1-pro", "temperature":0, "thinking":{"type":"disabled"}});
    let error = kimi::apply(&mut body, Api::Chat, None).unwrap_err();
    assert_eq!(error.param.as_deref(), Some("thinking"));
}
