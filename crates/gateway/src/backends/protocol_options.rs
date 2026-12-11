//! Translate public request shapes to the Dynamo wire format. Never drop a requested
//! enforcement policy or an execution resource merely to obtain a successful status.
use crate::{error::ApiError, protocol::Api};
use serde_json::{Value, json};

fn unsupported(field: &str, message: &str) -> ApiError {
    ApiError {
        code: "unsupported_parameter".into(),
        ..ApiError::invalid(field, message)
    }
}

pub(super) fn normalize(body: &mut Value, api: Api, cache_30m_hint: bool) -> Result<(), ApiError> {
    let Some(obj) = body.as_object_mut() else {
        return Err(ApiError::invalid("", "Expected an object."));
    };
    if api == Api::Responses
        && let Some(reasoning) = obj.get_mut("reasoning").and_then(Value::as_object_mut)
        && let Some(alias) = reasoning
            .remove("generate_summary")
            .filter(|v| !v.is_null())
    {
        if !matches!(alias.as_str(), Some("auto" | "concise" | "detailed")) {
            return Err(ApiError::invalid(
                "reasoning.generate_summary",
                "Unknown reasoning summary format.",
            ));
        }
        if reasoning
            .get("summary")
            .is_some_and(|v| !v.is_null() && v != &alias)
        {
            return Err(ApiError::invalid(
                "reasoning.generate_summary",
                "Conflicts with reasoning.summary.",
            ));
        }
        reasoning.insert("summary".into(), alias);
    }
    if api == Api::Chat {
        if let Some(id) = obj.remove("safety_identifier").filter(|v| !v.is_null()) {
            let id = id
                .as_str()
                .filter(|id| !id.is_empty() && id.chars().count() <= 64)
                .ok_or_else(|| {
                    ApiError::invalid(
                        "safety_identifier",
                        "Expected a nonempty identifier of at most 64 characters.",
                    )
                })?;
            // The older Chat schema carries the end-user abuse identifier in 'user'.
            if obj
                .get("user")
                .is_some_and(|old| !old.is_null() && old.as_str() != Some(id))
            {
                return Err(unsupported(
                    "safety_identifier",
                    "This backend cannot carry two different end-user identifiers.",
                ));
            }
            obj.insert("user".into(), json!(id));
        }
        if let Some(value) = obj.remove("prompt_cache_options").filter(|v| !v.is_null()) {
            let opts = value
                .as_object()
                .ok_or_else(|| ApiError::invalid("prompt_cache_options", "Expected an object."))?;
            // These two provider shapes use the normal automatic cache. They
            // must not alter partitioning or assert a minimum residence time.
            let advisory = cache_30m_hint
                && opts.len() == 2
                && matches!(
                    opts.get("mode").and_then(Value::as_str),
                    Some("explicit" | "implicit")
                )
                && opts.get("ttl").and_then(Value::as_str) == Some("30m");
            if !opts.is_empty() && !advisory {
                return Err(unsupported(
                    "prompt_cache_options",
                    "This backend uses automatic prefix caching and cannot enforce per-request cache mode or TTL.",
                ));
            }
        }
        if obj.get("moderation").is_some_and(|v| !v.is_null()) {
            return Err(unsupported(
                "moderation",
                "This backend has no configured input/output moderation executor.",
            ));
        }
    }
    if !matches!(api, Api::Messages | Api::CountTokens) {
        return Ok(());
    }
    if let Some(container) = obj.get("container").and_then(Value::as_object) {
        if !container.is_empty() {
            return Err(unsupported(
                "container",
                "This backend cannot attach an execution container or load skills.",
            ));
        }
        obj.remove("container");
    }
    for (mi, msg) in obj
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .enumerate()
    {
        if msg["role"] != "user" {
            continue;
        }
        for (bi, block) in msg
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .enumerate()
        {
            if block["type"] != "document" || block["source"]["type"] != "text" {
                continue;
            }
            let loc = format!("messages[{mi}].content[{bi}]");
            let Some(doc) = block.as_object() else {
                continue;
            };
            if doc.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "type" | "source" | "title" | "context" | "citations" | "cache_control"
                )
            }) {
                return Err(unsupported(&loc, "Unsupported text document option."));
            }
            if let Some(c) = doc.get("citations").filter(|v| !v.is_null()) {
                if !c
                    .as_object()
                    .is_some_and(|o| o.len() == 1 && o.get("enabled") == Some(&Value::Bool(false)))
                {
                    return Err(unsupported(
                        &format!("{loc}.citations"),
                        "Structured document citations are not available on this backend.",
                    ));
                }
            }
            let source = &block["source"];
            if source["media_type"] != "text/plain"
                || source.as_object().is_none_or(|o| {
                    o.keys()
                        .any(|k| !matches!(k.as_str(), "media_type" | "type" | "data"))
                })
            {
                return Err(ApiError::invalid(
                    format!("{loc}.source"),
                    "Expected a text/plain text source.",
                ));
            }
            let mut text = String::new();
            for field in ["title", "context"] {
                if let Some(v) = doc.get(field).filter(|v| !v.is_null()) {
                    let v = v.as_str().ok_or_else(|| {
                        ApiError::invalid(format!("{loc}.{field}"), "Expected text.")
                    })?;
                    text.push_str(field);
                    text.push_str(": ");
                    text.push_str(v);
                    text.push('\n');
                }
            }
            text.push_str(source["data"].as_str().ok_or_else(|| {
                ApiError::invalid(format!("{loc}.source.data"), "Expected literal plain text.")
            })?);
            let mut out = json!({"type":"text","text":text});
            if let Some(cache) = doc.get("cache_control") {
                out["cache_control"] = cache.clone();
            }
            *block = out;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_automatic_caching_never_change_the_cache_partition() {
        let mut body = json!({"safety_identifier":"a","prompt_cache_options":{},"prompt_cache_key":"shared","messages":[]});
        normalize(&mut body, Api::Chat, false).unwrap();
        assert_eq!(
            body,
            json!({"user":"a","prompt_cache_key":"shared","messages":[]})
        );
        for (mut invalid, field) in [
            (
                json!({"safety_identifier":"b","user":"a"}),
                "safety_identifier",
            ),
            (
                json!({"prompt_cache_options":{"ttl":"30m"}}),
                "prompt_cache_options",
            ),
            (
                json!({"moderation":{"policy":{"input":{"mode":"block"}}}}),
                "moderation",
            ),
        ] {
            assert_eq!(
                normalize(&mut invalid, Api::Chat, false)
                    .unwrap_err()
                    .param
                    .as_deref(),
                Some(field)
            );
        }
    }

    #[test]
    fn thirty_minute_hints_leave_the_normal_wire_request_unchanged() {
        let base = json!({"messages":[],"prompt_cache_key":"shared","user":"a"});
        for mode in ["implicit", "explicit"] {
            let mut b = base.clone();
            b["prompt_cache_options"] = json!({"mode":mode,"ttl":"30m"});
            assert!(normalize(&mut b.clone(), Api::Chat, false).is_err());
            normalize(&mut b, Api::Chat, true).unwrap();
            assert_eq!(b, base);
        }
        for opts in [
            json!({"ttl":"30m"}),
            json!({"mode":"pin","ttl":"30m"}),
            json!({"mode":"explicit","ttl":"1h"}),
            json!({"mode":"explicit","ttl":"30m","required":true}),
        ] {
            let mut b = json!({"messages":[],"prompt_cache_options":opts});
            assert_eq!(
                normalize(&mut b, Api::Chat, true)
                    .unwrap_err()
                    .param
                    .as_deref(),
                Some("prompt_cache_options")
            );
        }
    }

    #[test]
    fn text_documents_preserve_position_and_literal_bytes_without_decoding() {
        let doc = json!({"type":"document","title":"Title","context":"Facts","source":{"type":"text","media_type":"text/plain","data":"SGVsbG8="}});
        for api in [Api::Messages, Api::CountTokens] {
            let mut body = json!({"container":{},"messages":[{"role":"user","content":[doc,{"type":"text","text":"question"}]}]});
            normalize(&mut body, api, false).unwrap();
            assert!(body.get("container").is_none());
            assert_eq!(
                body["messages"][0]["content"],
                json!([{"type":"text","text":concat!("title: Title",'\n',"context: Facts",'\n',"SGVsbG8=")},{"type":"text","text":"question"}])
            );
        }
        for (mut b, field) in [
            (json!({"container":{"id":"existing"}}), "container"),
            (
                json!({"messages":[{"role":"user","content":[{"type":"document","source":doc["source"],"citations":{"enabled":true}}]}]}),
                "messages[0].content[0].citations",
            ),
        ] {
            assert_eq!(
                normalize(&mut b, Api::Messages, false)
                    .unwrap_err()
                    .param
                    .as_deref(),
                Some(field)
            );
        }
    }
    #[test]
    fn deprecated_summary_selects_the_requested_format() {
        let mut body = json!({"reasoning":{"generate_summary":"detailed","effort":"low"}});
        normalize(&mut body, Api::Responses, false).unwrap();
        assert_eq!(
            body,
            json!({"reasoning":{"summary":"detailed","effort":"low"}})
        );
        let mut bad = json!({"reasoning":{"generate_summary":"auto","summary":"concise"}});
        assert!(normalize(&mut bad, Api::Responses, false).is_err());
    }
}
