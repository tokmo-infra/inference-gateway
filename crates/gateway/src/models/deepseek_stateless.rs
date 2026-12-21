//! Explicit provider compatibility. Do not change generic Anthropic/OpenAI behavior.
use crate::error::invalid;
use crate::{
    config::rewrites::{Background, ParameterPolicy, Prompt},
    error::ApiError,
};
use serde_json::{Value, json};
fn identifier(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_:-.".contains(&b))
    })
}
pub(crate) fn responses(
    b: &mut Value,
    registry_empty: bool,
    policy: &ParameterPolicy,
    compat: bool,
    labels: &mut Vec<String>,
) -> Result<(), ApiError> {
    // Never convert a request for private state or a configured prompt into an inline request.
    if b.get("store").is_some_and(|v| v != false)
        || [
            "previous_response_id",
            "conversation",
            "previous_input_messages",
        ]
        .iter()
        .any(|k| !b[*k].is_null())
        || crate::protocol::reasoning_tokens::requested(b)
        || crate::protocol::reasoning_tokens::has_input(b)
    {
        return Ok(());
    }
    if !(b["input"].as_str().is_some_and(|s| !s.is_empty())
        || b["input"].as_array().is_some_and(|a| !a.is_empty()))
    {
        return Ok(());
    }
    if !b["prompt"].is_null() {
        if !registry_empty || (!compat && policy.prompt == Prompt::Model) {
            return Ok(());
        }
        let p = &b["prompt"];
        if !p.as_object().is_some_and(|m| {
            m.keys().all(|k| matches!(k.as_str(), "id" | "version"))
                && identifier(&p["id"])
                && (!m.contains_key("version") || identifier(&p["version"]))
        }) {
            return invalid(
                "prompt",
                "Expected an inline request with a prompt id and optional version.",
            );
        }
        if policy.prompt == Prompt::Reject {
            return invalid(
                "prompt",
                "This prompt is not registered. Supply the full prompt in input.",
            );
        }
        labels.push("prompt:ignored-inline".into());
        b.as_object_mut().unwrap().remove("prompt");
        b["store"] = json!(false);
    }
    if b["background"] == true && (compat || policy.background != Background::Model) {
        if policy.background == Background::Reject {
            return invalid(
                "background",
                "This inline request requires background:false.",
            );
        }
        labels.push("background:synchronous".into());
        b["background"] = json!(false);
        b["store"] = json!(false);
    }
    Ok(())
}
/// The provider does not execute containers. Only discard a well-formed descriptor;
/// leave tools (including any required server tool) to their existing validators.
pub(crate) fn messages(b: &mut Value) -> Result<(), ApiError> {
    if let Some(c) = b.get("container").filter(|v| !v.is_null()) {
        let valid = identifier(c)
            || c.as_object().is_some_and(|m| {
                m.keys().all(|k| matches!(k.as_str(), "id" | "skills"))
                    && (!m.contains_key("id") || identifier(&c["id"]))
                    && (!m.contains_key("skills")
                        || c["skills"].as_array().is_some_and(|a| {
                            a.len() <= 8
                                && a.iter().all(|s| {
                                    s.as_object().is_some_and(|o| {
                                        o.keys().all(|k| {
                                            matches!(k.as_str(), "type" | "skill_id" | "version")
                                        })
                                    }) && matches!(s["type"].as_str(), Some("anthropic" | "custom"))
                                        && identifier(&s["skill_id"])
                                        && (s.get("version").is_none() || identifier(&s["version"]))
                                })
                        }))
            });
        if !valid {
            return invalid("container", "Invalid container or skill descriptor.");
        }
        b.as_object_mut().unwrap().remove("container");
    }
    // A provider may answer using plain text. Prior char_location evidence must
    // point into an earlier inline document; never turn it into a new model citation.
    let mut docs = Vec::new();
    let mut budget = 8usize << 20;
    for (index, m) in b["messages"].as_array().into_iter().flatten().enumerate() {
        if !m.is_object() {
            return invalid(format!("messages[{index}]"), "Expected a message object.");
        }
        for part in m["content"].as_array().into_iter().flatten() {
            if m["role"] == "user" && part["type"] == "document" {
                let src = &part["source"];
                docs.push(
                    if src["type"] == "text" && src["media_type"] == "text/plain" {
                        src["data"].as_str()
                    } else {
                        None
                    },
                );
            } else if m["role"] == "assistant"
                && part["type"] == "text"
                && !part["citations"].is_null()
            {
                let err = || {
                    ApiError::invalid(
                        "messages.content.citations",
                        "Expected a matching document citation or valid prior web search citation.",
                    )
                };
                for c in part["citations"].as_array().ok_or_else(err)? {
                    // This is metadata on client-supplied history, never an instruction to fetch
                    // the URL or accept the opaque index as a trusted tool result.
                    if c["type"] == "web_search_result_location" {
                        let valid = c["cited_text"].is_string()
                            && c["encrypted_index"].as_str().is_some_and(|s| !s.is_empty())
                            && (c["title"].is_null() || c["title"].is_string())
                            && c["url"]
                                .as_str()
                                .and_then(|s| url::Url::parse(s).ok())
                                .is_some_and(|u| {
                                    matches!(u.scheme(), "http" | "https") && u.host().is_some()
                                });
                        if !valid {
                            return Err(err());
                        }
                        continue;
                    }
                    if c["type"] != "char_location" {
                        return Err(err());
                    }
                    let idx = c["document_index"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(err)?;
                    let doc = docs.get(idx).copied().flatten().ok_or_else(err)?;
                    budget = budget.checked_sub(doc.len()).ok_or_else(err)?;
                    let start = c["start_char_index"].as_u64().ok_or_else(err)?;
                    let end = c["end_char_index"].as_u64().ok_or_else(err)?;
                    if end <= start || end > doc.len() as u64 {
                        return Err(err());
                    }
                    let at = |n| {
                        doc.char_indices()
                            .map(|(i, _)| i)
                            .chain(std::iter::once(doc.len()))
                            .nth(n)
                    };
                    let (a, z) = (
                        at(start as usize).ok_or_else(err)?,
                        at(end as usize).ok_or_else(err)?,
                    );
                    if c["cited_text"].as_str() != Some(&doc[a..z]) {
                        return Err(err());
                    }
                }
            }
        }
    }
    for m in b
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let user = m["role"] == "user";
        let assistant = m["role"] == "assistant";
        for part in m
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if (user
                && part["type"] == "document"
                && part["source"]["type"] == "text"
                && part["citations"] == json!({"enabled":true}))
                || (assistant && part["type"] == "text" && part["citations"].is_array())
            {
                part.as_object_mut().unwrap().remove("citations");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_features_and_malformed_store_are_never_downgraded() {
        for (field, value) in [
            ("store", json!(true)),
            ("store", json!("yes")),
            ("previous_response_id", json!("x")),
            ("conversation", json!("y")),
            ("include", json!(["reasoning.encrypted_content"])),
        ] {
            let mut b =
                json!({"input":"inline","background":true,"prompt":{"id":"p","version":"1"}});
            b[field] = value;
            let old = b.clone();
            responses(&mut b, true, &ParameterPolicy::default(), true, &mut vec![]).unwrap();
            assert_eq!(b, old);
        }
        let b = json!({"input":"inline","background":true,"prompt":{"id":"p","version":"1"}});
        let mut with_registry = b.clone();
        responses(
            &mut with_registry,
            false,
            &ParameterPolicy::default(),
            true,
            &mut vec![],
        )
        .unwrap();
        assert_eq!(with_registry, b);
        let mut inline = b;
        responses(
            &mut inline,
            true,
            &ParameterPolicy::default(),
            true,
            &mut vec![],
        )
        .unwrap();
        assert_eq!(
            inline,
            json!({"input":"inline","background":false,"store":false})
        );
    }
    #[test]
    fn malformed_messages_and_strict_inline_controls() {
        for item in [json!("bad"), json!(42), json!(null), json!([])] {
            let mut value = json!({"messages":[{"role":"user","content":"ok"},item]});
            let err = messages(&mut value).unwrap_err();
            assert_eq!(err.status, 400);
            assert_eq!(err.param.as_deref(), Some("messages[1]"));
        }
        let policy: ParameterPolicy =
            serde_json::from_value(json!({"background":"reject","prompt":"reject"})).unwrap();
        for field in ["background", "prompt"] {
            let mut value = json!({"input":"x"});
            value[field] = if field == "background" {
                json!(true)
            } else {
                json!({"id":"p"})
            };
            let err = responses(&mut value, true, &policy, true, &mut Vec::new()).unwrap_err();
            assert_eq!(err.param.as_deref(), Some(field));
        }
    }
    #[test]
    fn prior_web_citation_is_metadata_only() {
        let input = json!({"messages":[{"role":"assistant","content":[{"type":"text","text":"Here is the news.","citations":[{"type":"web_search_result_location","url":"https://example.com/news","title":"Example News","cited_text":"Example news.","encrypted_index":"AAAAAAA="}]}]}]});
        let mut bad = input.clone();
        bad["messages"][0]["content"][0]["citations"][0]["encrypted_index"] = json!(true);
        assert!(messages(&mut bad).is_err());
        let mut valid = input;
        messages(&mut valid).unwrap();
        assert_eq!(
            valid["messages"][0]["content"][0],
            json!({"type":"text","text":"Here is the news."})
        );
    }
    #[test]
    fn history_offsets_are_unicode_chars_and_never_invent_a_quote() {
        let mut b = json!({"tools":[{"name":"client"}],"container":{"id":"c","skills":[{"type":"custom","skill_id":"s"}]},"messages":[{"role":"user","content":[{"type":"document","source":{"type":"text","media_type":"text/plain","data":"天🌤蓝"},"citations":{"enabled":true}}]},{"role":"assistant","content":[{"type":"text","text":"蓝","citations":[{"type":"char_location","cited_text":"🌤蓝","document_index":0,"start_char_index":1,"end_char_index":3}]}]}]});
        let mut corrupted = b.clone();
        corrupted["messages"][1]["content"][0]["citations"][0]["end_char_index"] = json!(4);
        assert!(messages(&mut corrupted).is_err());
        messages(&mut b).unwrap();
        assert!(b.get("container").is_none());
        assert_eq!(b["tools"], json!([{"name":"client"}]));
        assert_eq!(
            b["messages"][1]["content"][0],
            json!({"type":"text","text":"蓝"})
        );
        assert_eq!(b["messages"][0]["content"][0]["source"]["data"], "天🌤蓝");
    }
}
