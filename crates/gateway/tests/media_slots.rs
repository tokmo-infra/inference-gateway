use serde_json::{Value, json};
use tokmo_gateway::{media, protocol::Api};

fn locations(body: &Value, api: Api) -> Vec<(String, String, bool)> {
    media::slots(body, api)
        .into_iter()
        .map(|s| {
            assert!(
                media::kind(body.pointer(&s.pointer).unwrap()["type"].as_str().unwrap()).is_some()
            );
            (s.pointer, s.location, s.user)
        })
        .collect()
}

#[test]
fn chat_ignores_text_and_preserves_media_order_and_indexes() {
    let body = json!({"messages":[
        {"role":"system","content":"image_url"},
        {"role":"user","content":[{"type":"text","text":"data:image/png;base64,x"}]},
        {"role":"user","content":[{"type":"input_image"},{"type":"image_url"},null,{"type":"video_url"}]},
        {"role":"assistant","content":[{"type":"image_url"}]}
    ]});
    assert_eq!(
        locations(&body, Api::Chat),
        [
            (
                "/messages/2/content/1".into(),
                "messages[2].content[1]".into(),
                true
            ),
            (
                "/messages/2/content/3".into(),
                "messages[2].content[3]".into(),
                true
            ),
            (
                "/messages/3/content/0".into(),
                "messages[3].content[0]".into(),
                false
            ),
        ]
    );
}

#[test]
fn messages_media_visits_only_one_tool_result_level() {
    let body = json!({"messages":[{"role":"user","content":[
        {"type":"tool_result","content":[{"type":"text"},{"type":"image"},
            {"type":"tool_result","content":[{"type":"video"}]}]},
        {"type":"video"}
    ]}]});
    for api in [Api::Messages, Api::CountTokens] {
        assert_eq!(
            locations(&body, api),
            [
                (
                    "/messages/0/content/0/content/1".into(),
                    "messages[0].content[0].content[1]".into(),
                    true
                ),
                (
                    "/messages/0/content/1".into(),
                    "messages[0].content[1]".into(),
                    true
                ),
            ]
        );
    }
}

#[test]
fn responses_media_preserves_tool_output_and_deepseek_history_roots() {
    let mut body = json!({"model":"deepseek-v4.1-flash-1017",
        "input":[{"type":"function_call_output","output":[{"type":"input_image"}]},
            {"type":"function_call","content":[{"type":"input_image"}]}],
        "previous_input_messages":[{"role":"user","content":[{"type":"input_video"}]}]
    });
    let found = locations(&body, Api::Responses);
    assert_eq!(
        found,
        [
            (
                "/input/0/output/0".into(),
                "input[0].output[0]".into(),
                false
            ),
            (
                "/previous_input_messages/0/content/0".into(),
                "previous_input_messages[0].content[0]".into(),
                true
            ),
        ]
    );
    body["model"] = json!("other");
    assert_eq!(locations(&body, Api::Responses), found[..1]);
}

#[test]
fn video_cache_key_checks_decoded_size_even_for_equal_wire_lengths() {
    let key = |data| media::inline_key("video", "kimi-live-v1", "test", "video/mp4", data, 1);
    assert!(key("YQ==").is_ok());
    let err = key("YWE=").unwrap_err();
    assert_eq!(err.status, 413);
    assert_eq!(err.code, "media_too_large");
}
