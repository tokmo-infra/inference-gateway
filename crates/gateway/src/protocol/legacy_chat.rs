//! Chat's legacy function dialect over the structured function-tool wire.
//!
//! Keep the result of request preparation per request. Only project replies for
//! legacy callers, and keep one stream projector for the lifetime of a reply.
use super::errors::truthy;
use crate::error::ApiError;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

type Result<T> = std::result::Result<T, ApiError>;

fn present<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|v| !v.is_null())
}

fn name(v: &Value) -> Option<&str> {
    v.get("name").and_then(nonempty)
}

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

fn complete_function(v: &Value) -> bool {
    name(v).is_some() && v.get("arguments").is_some_and(Value::is_string)
}

/// Translate the old request dialect to Chat tools. Returns whether to restore
/// the legacy reply dialect. A modern-only request is left unchanged.
pub fn prepare_request(body: &mut Value) -> Result<bool> {
    let obj = body
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("", "Expected a Chat request object."))?;
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let legacy_history = messages.is_some_and(|messages| {
        messages.iter().any(|m| {
            m["role"] == "function" || m.get("function_call").is_some_and(|v| !v.is_null())
        })
    });
    if present(obj, "functions").is_none()
        && present(obj, "function_call").is_none()
        && !legacy_history
    {
        return Ok(false);
    }
    for key in ["tools", "tool_choice"] {
        if present(obj, key).is_some() {
            return Err(ApiError::invalid(
                key,
                "Cannot mix modern tool controls with legacy Chat functions.",
            ));
        }
    }
    if present(obj, "parallel_tool_calls").is_some_and(|v| v != false) {
        return Err(ApiError::invalid(
            "parallel_tool_calls",
            "Legacy Chat can represent only one function call per choice.",
        ));
    }

    let mut declared = HashSet::new();
    if let Some(functions) = present(obj, "functions") {
        let functions = functions
            .as_array()
            .filter(|fs| !fs.is_empty())
            .ok_or_else(|| {
                ApiError::invalid(
                    "functions",
                    "Expected a nonempty array of function definitions.",
                )
            })?;
        for (i, function) in functions.iter().enumerate() {
            let key = || format!("functions[{i}].name");
            let name = name(function)
                .ok_or_else(|| ApiError::invalid(key(), "Expected a function name."))?;
            if !declared.insert(name) {
                return Err(ApiError::invalid(key(), "Duplicate function name."));
            }
        }
    }
    let choice = match present(obj, "function_call") {
        None => (!declared.is_empty()).then(|| json!("auto")),
        Some(v) if matches!(v.as_str(), Some("auto" | "none")) => Some(v.clone()),
        Some(v) => {
            let name = name(v).filter(|_| v.as_object().is_some_and(|o| o.len() == 1));
            let name = name.ok_or_else(|| {
                ApiError::invalid(
                    "function_call",
                    "Expected auto, none, or an object with a function name.",
                )
            })?;
            if !declared.contains(name) {
                return Err(ApiError::invalid(
                    "function_call.name",
                    "The selected function must be declared in functions.",
                ));
            }
            Some(json!({"type":"function", "function":{"name":name}}))
        }
    };
    // Validate and plan history edits before touching the request (including when
    // only the history is legacy). Leave bulk message content in place.
    if messages.is_none() && present(obj, "messages").is_some() {
        return Err(ApiError::invalid(
            "messages",
            "Expected an array of Chat messages.",
        ));
    }
    let edits = messages.map(history_edits).transpose()?.unwrap_or_default();
    if let Some(Value::Array(functions)) = obj.remove("functions") {
        obj.insert(
            "tools".into(),
            Value::Array(
                functions
                    .into_iter()
                    .map(|f| json!({"type":"function", "function":f}))
                    .collect(),
            ),
        );
    }
    obj.remove("function_call");
    if let Some(choice) = choice {
        obj.insert("tool_choice".into(), choice);
    }
    obj.insert("parallel_tool_calls".into(), json!(false));
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for (i, edit) in edits {
            let message = messages[i].as_object_mut().unwrap();
            match edit {
                HistoryEdit::Call(id) => {
                    let function = message.remove("function_call").unwrap();
                    message.insert(
                        "tool_calls".into(),
                        json!([{"id":id, "type":"function", "function":function}]),
                    );
                }
                HistoryEdit::Output(id) => {
                    message.insert("role".into(), json!("tool"));
                    message.remove("name");
                    message.insert("tool_call_id".into(), json!(id));
                }
            }
        }
        for message in messages.iter_mut().filter_map(Value::as_object_mut) {
            if message.get("function_call").is_some_and(Value::is_null) {
                message.remove("function_call");
            }
        }
    }
    Ok(true)
}

enum HistoryEdit {
    Call(String),
    Output(String),
}

fn history_edits(messages: &[Value]) -> Result<Vec<(usize, HistoryEdit)>> {
    let reserved: HashSet<_> = messages
        .iter()
        .flat_map(|m| {
            m["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["id"].as_str())
                .chain(m["tool_call_id"].as_str())
        })
        .collect();
    let mut seen = HashSet::new();
    let mut pending = HashMap::<String, &str>::new();
    let mut batch_size = 0;
    let mut edits = Vec::new();
    for (i, msg) in messages.iter().enumerate() {
        let path = |field: &str| format!("messages[{i}]{field}");
        let role = msg["role"].as_str();
        let call = msg.get("function_call").filter(|v| !v.is_null());
        let calls = msg.get("tool_calls").filter(|v| !v.is_null());
        if call.is_some() && (role != Some("assistant") || calls.is_some()) {
            return Err(ApiError::invalid(
                path(".function_call"),
                "Expected a legacy assistant call without tool_calls.",
            ));
        }
        if calls.is_some() && role != Some("assistant") {
            return Err(ApiError::invalid(
                path(".tool_calls"),
                "Only assistant messages may contain tool_calls.",
            ));
        }
        match role {
            Some("function") => {
                if msg.get("tool_call_id").is_some_and(|v| !v.is_null()) {
                    return Err(ApiError::invalid(
                        path(".tool_call_id"),
                        "A legacy function result must identify its call by name.",
                    ));
                }
                if batch_size != 1 || pending.len() != 1 {
                    return Err(ApiError::invalid(
                        path(".name"),
                        "A legacy function result must follow exactly one outstanding call.",
                    ));
                }
                let (id, expected_name) = pending.iter().next().unwrap();
                if name(msg) != Some(*expected_name) {
                    return Err(ApiError::invalid(
                        path(".name"),
                        "The function result name does not match its preceding call.",
                    ));
                }
                edits.push((i, HistoryEdit::Output(id.clone())));
                pending.clear();
            }
            Some("tool") => {
                let id = msg.get("tool_call_id").and_then(nonempty);
                if !id.is_some_and(|id| pending.remove(id).is_some()) {
                    return Err(ApiError::invalid(
                        path(".tool_call_id"),
                        "No outstanding call matches this tool result.",
                    ));
                }
            }
            _ => {
                if !pending.is_empty() {
                    return Err(ApiError::invalid(
                        path(""),
                        "Expected results for the preceding assistant calls before continuing.",
                    ));
                }
                if let Some(call) = call {
                    if !complete_function(call) {
                        return Err(ApiError::invalid(
                            path(".function_call"),
                            "Expected a function name and string arguments.",
                        ));
                    }
                    let id = (0usize..)
                        .map(|n| format!("call_legacy_{i}_{n}"))
                        .find(|id| !reserved.contains(id.as_str()))
                        .unwrap();
                    pending.insert(id.clone(), name(call).unwrap());
                    edits.push((i, HistoryEdit::Call(id)));
                } else if let Some(calls) = calls {
                    let calls = calls.as_array().ok_or_else(|| {
                        ApiError::invalid(
                            path(".tool_calls"),
                            "Expected an array of structured calls.",
                        )
                    })?;
                    for (j, call) in calls.iter().enumerate() {
                        let field = |key: &str| path(&format!(".tool_calls[{j}].{key}"));
                        let id = call
                            .get("id")
                            .and_then(nonempty)
                            .filter(|id| seen.insert(*id))
                            .ok_or_else(|| {
                                ApiError::invalid(field("id"), "Expected a unique tool call ID.")
                            })?;
                        if call["type"] != "function" || !complete_function(&call["function"]) {
                            return Err(ApiError::invalid(
                                field("function"),
                                "Expected a structured function call with string arguments.",
                            ));
                        }
                        pending.insert(id.to_owned(), name(&call["function"]).unwrap());
                    }
                }
                batch_size = pending.len();
            }
        }
    }
    if !pending.is_empty() {
        return Err(ApiError::invalid(
            "messages",
            "Missing results for the final assistant calls.",
        ));
    }
    Ok(edits)
}

fn response_error(message: &'static str) -> ApiError {
    ApiError {
        status: 502,
        code: "legacy_function_call_unrepresentable".into(),
        message: message.into(),
        param: None,
    }
}

fn single_call(v: Option<&Value>) -> Result<Option<&Value>> {
    let Some(v) = v else { return Ok(None) };
    let calls = v
        .as_array()
        .ok_or_else(|| response_error("Expected an upstream tool_calls array."))?;
    match calls.as_slice() {
        [] => Ok(None),
        [call] if call.is_object() => Ok(Some(call)),
        [_] => Err(response_error("Expected an upstream tool call object.")),
        _ => Err(response_error(
            "Legacy Chat cannot represent multiple tool calls in one choice.",
        )),
    }
}

fn restore_finish(choice: &mut Map<String, Value>, called: bool) -> Result<()> {
    if matches!(
        present(choice, "finish_reason").and_then(Value::as_str),
        Some("tool_calls" | "function_call")
    ) {
        if !called {
            return Err(response_error(
                "The upstream tool finish has no representable function call.",
            ));
        }
        choice.insert("finish_reason".into(), json!("function_call"));
    }
    Ok(())
}

/// Restore each successful non-streaming choice to the legacy function shape.
pub fn restore_response(value: &mut Value) -> Result<()> {
    let choices = value
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| response_error("Expected upstream Chat choices."))?;
    for choice in choices {
        let choice = choice
            .as_object_mut()
            .ok_or_else(|| response_error("Expected an upstream Chat choice."))?;
        let message = choice
            .get_mut("message")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| response_error("Expected an upstream Chat message."))?;
        let legacy = present(message, "function_call");
        let modern = single_call(present(message, "tool_calls"))?;
        let function = match (legacy, modern) {
            (Some(_), Some(_)) => {
                return Err(response_error(
                    "Upstream supplied both function_call and tool_calls.",
                ));
            }
            (None, Some(call)) if call["type"] == "function" => Some(&call["function"]),
            (_, Some(_)) => {
                return Err(response_error(
                    "Legacy Chat can represent only function tools.",
                ));
            }
            (legacy, None) => legacy,
        };
        if function.is_some_and(|f| !complete_function(f)) {
            return Err(response_error(
                "The upstream function call needs a name and string arguments.",
            ));
        }
        let called = function.is_some();
        if modern.is_some() {
            message.insert("function_call".into(), function.unwrap().clone());
        }
        message.remove("tool_calls");
        restore_finish(choice, called)?;
    }
    Ok(())
}

#[derive(Default)]
pub struct LegacyChatStream {
    calls: HashMap<u64, StreamCall>,
    id_bytes: usize,
}

struct StreamCall {
    modern: bool,
    id: Option<String>,
    has_name: bool,
    has_arguments: bool,
    finished: bool,
}

impl LegacyChatStream {
    pub(super) fn buffered(&self) -> usize {
        // Account for retained map entries, control bytes, and owned IDs.
        self.calls.capacity() * (std::mem::size_of::<(u64, StreamCall)>() + 1) + self.id_bytes
    }

    /// Restore a decoded SSE data value, before the current frame is emitted.
    /// Pass through usage-only and error frames and [DONE]. On error the caller
    /// must terminate with an SSE error; do not emit this frame or success [DONE].
    pub fn project_chunk(&mut self, value: &mut Value) -> Result<()> {
        if value == "[DONE]" {
            if self.calls.values().any(|call| !call.finished) {
                return Err(response_error(
                    "The upstream stream ended with an unfinished function call.",
                ));
            }
            *self = Self::default();
            return Ok(());
        }
        if value.get("error").is_some_and(truthy)
            || matches!(value["type"].as_str(), Some("error" | "response.failed"))
            || value["object"] == "error"
        {
            // The existing projector owns error sanitization and may discard a
            // trailing [DONE]. An abandoned call must not create a second error.
            *self = Self::default();
            return Ok(());
        }
        let choices = value
            .get_mut("choices")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| response_error("Expected upstream Chat stream choices."))?;
        for choice in choices {
            let index = choice["index"]
                .as_u64()
                .ok_or_else(|| response_error("Expected an upstream Chat choice index."))?;
            if self.calls.get(&index).is_some_and(|s| s.finished) {
                return Err(response_error(
                    "The upstream choice continued after its function call finished.",
                ));
            }
            let choice = choice.as_object_mut().unwrap();
            if let Some(delta) = choice.get_mut("delta").filter(|v| !v.is_null()) {
                let delta = delta
                    .as_object_mut()
                    .ok_or_else(|| response_error("Expected an upstream Chat delta object."))?;
                self.project_delta(index, delta)?;
            }
            if present(choice, "finish_reason").is_none() {
                continue;
            }
            let state = self.calls.get_mut(&index);
            if state.as_ref().is_some_and(|s| !s.has_name || !s.has_arguments) {
                return Err(response_error(
                    "The upstream function call needs a name and string arguments.",
                ));
            }
            restore_finish(choice, state.is_some())?;
            if let Some(state) = state {
                state.finished = true;
                if let Some(id) = state.id.take() {
                    self.id_bytes -= id.capacity();
                }
            }
        }
        Ok(())
    }

    fn project_delta(&mut self, index: u64, delta: &mut Map<String, Value>) -> Result<()> {
        let modern = single_call(present(delta, "tool_calls"))?;
        let legacy = present(delta, "function_call");
        if modern.is_some() && legacy.is_some() {
            return Err(response_error(
                "Upstream supplied both function_call and tool_calls.",
            ));
        }
        let (is_modern, id, function) = if let Some(call) = modern {
            if call["index"].as_u64() != Some(0) {
                return Err(response_error(
                    "Legacy Chat cannot represent a second or invalid tool call index.",
                ));
            }
            if !call["type"].is_null() && call["type"] != "function" {
                return Err(response_error(
                    "Legacy Chat can represent only function tools.",
                ));
            }
            let id = call
                .get("id")
                .filter(|v| !v.is_null())
                .map(|v| {
                    nonempty(v).ok_or_else(|| response_error("Invalid upstream tool call ID."))
                })
                .transpose()?;
            (true, id, call.get("function").filter(|v| !v.is_null()))
        } else if let Some(call) = legacy {
            (false, None, Some(call))
        } else {
            delta.remove("tool_calls");
            return Ok(());
        };
        let mut fragment = Map::new();
        if let Some(f) = function {
            let f = f
                .as_object()
                .ok_or_else(|| response_error("Expected an upstream function call fragment."))?;
            for key in ["name", "arguments"] {
                if let Some(v) = present(f, key) {
                    if !v.is_string() {
                        return Err(response_error(
                            "Expected string fields in the upstream function call fragment.",
                        ));
                    }
                    fragment.insert(key.into(), v.clone());
                }
            }
        }
        let state = self.calls.entry(index).or_insert_with(|| StreamCall {
            modern: is_modern,
            id: None,
            has_name: false,
            has_arguments: false,
            finished: false,
        });
        if state.modern != is_modern {
            return Err(response_error(
                "Upstream mixed legacy and structured calls in one choice.",
            ));
        }
        if let Some(id) = id {
            if state.id.as_deref().is_some_and(|previous| previous != id) {
                return Err(response_error(
                    "Legacy Chat cannot represent a second tool call ID in one choice.",
                ));
            }
            if state.id.is_none() {
                let id = id.to_owned();
                self.id_bytes += id.capacity();
                state.id = Some(id);
            }
        }
        state.has_name |= fragment.get("name").and_then(nonempty).is_some();
        state.has_arguments |= fragment.contains_key("arguments");
        delta.remove("tool_calls");
        if fragment.is_empty() {
            delta.remove("function_call");
        } else {
            delta.insert("function_call".into(), Value::Object(fragment));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finishing_named_call_requires_arguments_in_that_choice() {
        for (delta, reason) in [
            (json!({"function_call":{"name":"lookup"}}), "function_call"),
            (
                json!({"tool_calls":[{"index":0,"function":{"name":"lookup","arguments":null}}]}),
                "tool_calls",
            ),
            (json!({"function_call":{"name":"lookup"}}), "stop"),
        ] {
            let mut stream = LegacyChatStream::default();
            stream
                .project_chunk(&mut json!({"choices":[
                    {"index":0,"delta":delta},
                    {"index":1,"delta":{"function_call":{"name":"other","arguments":"{}"}}}
                ]}))
                .unwrap();
            let mut finish = json!({"choices":[{"index":0,"finish_reason":reason}]});
            let error = stream.project_chunk(&mut finish).unwrap_err();
            assert_eq!(error.status, 502);
            assert_eq!(error.code, "legacy_function_call_unrepresentable");
            assert_eq!(finish["choices"][0]["finish_reason"], reason);
        }
    }
}
