//! Bounded incremental framing and protocol-owned response projection.
use super::{
    Api,
    errors::{sanitize_api_event, truthy},
};
use crate::protocol::sse::{Frames, Framing};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ProtocolFailure(pub &'static str);
type Result<T> = std::result::Result<T, ProtocolFailure>;
fn fail<T>(message: &'static str) -> Result<T> {
    Err(ProtocolFailure(message))
}

fn count(v: &Value) -> Result<u64> {
    v.as_u64()
        .ok_or(ProtocolFailure("missing or invalid measured usage"))
}

/// Some Kimi Chat responses put the measured hit count directly in usage.
/// OpenAI consumers read prompt_tokens_details; keep the native field too.
pub fn kimi_chat_cache(value: &mut Value) {
    let raw = &value["usage"];
    let (Some(cached), Some(prompt)) =
        (raw["cached_tokens"].as_u64(), raw["prompt_tokens"].as_u64())
    else {
        return;
    };
    let aliases = [
        &raw["prompt_cache_hit_tokens"],
        &raw["input_tokens_details"]["cached_tokens"],
    ];
    if cached > prompt
        || aliases
            .iter()
            .any(|v| !v.is_null() && v.as_u64() != Some(cached))
    {
        return;
    }
    let Some(usage) = value.get_mut("usage").and_then(Value::as_object_mut) else {
        return;
    };
    let details = usage
        .entry("prompt_tokens_details")
        .or_insert_with(|| json!({}));
    if details.is_null() {
        *details = json!({});
    }
    if let Some(fields) = details.as_object_mut() {
        // Even an explicit measured zero takes priority over a vendor alias.
        if fields.get("cached_tokens").is_none_or(Value::is_null) {
            fields.insert("cached_tokens".into(), json!(cached));
        }
    }
}

pub fn measured_usage(value: &Value, api: Api, deepseek: bool) -> Result<Value> {
    let mut usage = value
        .as_object()
        .ok_or(ProtocolFailure("missing measured usage"))?
        .clone();
    if api == Api::Messages {
        for name in ["input_tokens", "cache_read_input_tokens", "output_tokens"] {
            count(&value[name])?;
        }
        if usage
            .get("cache_creation_input_tokens")
            .is_none_or(Value::is_null)
        {
            if deepseek {
                usage.insert("cache_creation_input_tokens".into(), json!(0));
            } else {
                usage.remove("cache_creation_input_tokens");
            }
        } else {
            count(&usage["cache_creation_input_tokens"])?;
        }
        usage.remove("total_tokens");
    } else {
        let (prompt, output) = if api == Api::Chat {
            ("prompt_tokens", "completion_tokens")
        } else {
            ("input_tokens", "output_tokens")
        };
        let input = count(&value[prompt])?;
        let generated = count(&value[output])?;
        let cached = count(&value[format!("{prompt}_details")]["cached_tokens"])?;
        let total = count(&value["total_tokens"])?;
        if cached > input || input.checked_add(generated) != Some(total) {
            return fail("inconsistent measured usage");
        }
        if deepseek && api == Api::Chat {
            usage.insert("prompt_cache_hit_tokens".into(), json!(cached));
            usage.insert("prompt_cache_miss_tokens".into(), json!(input - cached));
        }
    }
    for name in ["completion_tokens_details", "output_tokens_details"] {
        if let Some(details) = usage.get_mut(name).and_then(Value::as_object_mut)
            && details.get("reasoning_tokens").is_none_or(Value::is_null)
        {
            details.remove("reasoning_tokens");
            if details.is_empty() {
                usage.remove(name);
            }
        }
    }
    Ok(Value::Object(usage))
}

fn reasoning_fields(message: Option<&mut Value>, deepseek: bool) {
    if !deepseek {
        return;
    }
    if let Some(message) = message.and_then(Value::as_object_mut) {
        for name in ["reasoning", "reasoning_content"] {
            if message.get(name).is_some_and(|v| v.is_null() || v == "") {
                message.remove(name);
            }
        }
        if let Some(text) = message
            .get("reasoning_content")
            .filter(|v| truthy(v))
            .cloned()
        {
            message.entry("reasoning").or_insert(text);
        }
    }
}

fn stop_fields(value: &mut Value) -> Result<()> {
    let Some(obj) = value.as_object_mut() else {
        return fail("invalid Messages object");
    };
    if obj.get("stop_reason").and_then(Value::as_str) == Some("stop_sequence") {
        if !obj
            .get("stop_sequence")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return fail("missing matched stop sequence");
        }
    } else {
        obj.entry("stop_sequence").or_insert(Value::Null);
    }
    Ok(())
}

pub fn fix_created(value: &mut Value) {
    if let Some(number) = value
        .get("created_at")
        .filter(|v| v.is_f64())
        .and_then(Value::as_f64)
        && number.is_finite()
        && number >= i64::MIN as f64
        && number <= i64::MAX as f64
    {
        value["created_at"] = json!(number as i64);
    }
}

/// Empty per-turn vectors carry no measured token counts. Omit the placeholders
/// while preserving populated backend statistics and user-owned JSON.
pub fn responses_usage(value: &mut Value) {
    let Some(usage) = value.get_mut("usage").and_then(Value::as_object_mut) else {
        return;
    };
    for (detail, fields) in [
        (
            "input_tokens_details",
            ["input_tokens_per_turn", "cached_tokens_per_turn"],
        ),
        (
            "output_tokens_details",
            ["output_tokens_per_turn", "tool_output_tokens_per_turn"],
        ),
    ] {
        if let Some(details) = usage.get_mut(detail).and_then(Value::as_object_mut) {
            for field in fields {
                if details
                    .get(field)
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
                {
                    details.remove(field);
                }
            }
        }
    }
}

pub(crate) fn is_error(value: &Value) -> bool {
    value.get("error").is_some_and(truthy)
        || value["object"] == "error"
        || matches!(value["type"].as_str(), Some("error" | "response.failed"))
        || value["status"] == "failed"
}

pub fn project_response(value: &mut Value, api: Api, deepseek: bool) -> Result<()> {
    if !value.is_object() || value.get("error").is_some_and(truthy) {
        return fail("invalid backend response");
    }
    value["usage"] = measured_usage(&value["usage"], api, deepseek)?;
    match api {
        Api::Chat => {
            if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
                for choice in choices {
                    reasoning_fields(choice.get_mut("message"), deepseek);
                }
            }
        }
        Api::Responses => {
            responses_usage(value);
            fix_created(value);
        }
        Api::Messages if deepseek => stop_fields(value)?,
        _ => (),
    }
    Ok(())
}

pub fn encode_event(event: &str, value: &Value) -> Vec<u8> {
    let mut result = Vec::new();
    if !event.is_empty() {
        result.extend_from_slice(b"event: ");
        result.extend_from_slice(event.as_bytes());
        result.push(b'\n');
    }
    result.extend_from_slice(b"data: ");
    if value == "[DONE]" {
        result.extend_from_slice(b"[DONE]");
    } else {
        serde_json::to_writer(&mut result, value).expect("JSON value serializes");
    }
    result.extend_from_slice(b"\n\n");
    result
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Signals {
    pub event: bool,
    pub reasoning: bool,
    pub text: bool,
    pub tool: bool,
}
impl Signals {
    fn observe(&mut self, v: &Value) {
        if !v.is_object() {
            return;
        }
        self.event |= v["type"] != "ping";
        let nonempty = |x: &Value| x.as_str().is_some_and(|s| !s.is_empty());
        for c in v["choices"].as_array().into_iter().flatten() {
            let d = &c["delta"];
            self.text |= nonempty(&d["content"]);
            self.reasoning |= nonempty(&d["reasoning"]) || nonempty(&d["reasoning_content"]);
            self.tool |= d["tool_calls"].as_array().is_some_and(|a| !a.is_empty())
                || d["function_call"].is_object();
        }
        match v["type"].as_str().unwrap_or_default() {
            "content_block_start" | "content_block_delta" => {
                let block = if v["content_block"].is_object() {
                    &v["content_block"]
                } else {
                    &v["delta"]
                };
                self.text |= nonempty(&block["text"]);
                self.reasoning |= nonempty(&block["thinking"]);
                self.tool |= matches!(
                    block["type"].as_str(),
                    Some("tool_use" | "server_tool_use" | "input_json_delta")
                );
            }
            "response.output_text.delta" => self.text |= nonempty(&v["delta"]),
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                self.reasoning |= nonempty(&v["delta"])
            }
            "response.output_item.added" => {
                self.tool |= v["item"]["type"]
                    .as_str()
                    .is_some_and(|t| t.ends_with("_call"))
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                self.tool |= nonempty(&v["delta"])
            }
            _ => (),
        }
    }
}

// Keep only public, bounded metadata. A chunk rejected after projection (or
// buffered for persistence) has not advanced the client's sequence number.
#[derive(Default)]
struct ResponseProgress {
    model: String,
    id: Option<String>,
    created_at: Option<i64>,
    next: u64,
    delivered: u64,
}

pub struct Projector {
    response_progress: Option<ResponseProgress>,
    pub(crate) signals: Signals,
    pub(crate) history: Option<crate::history::events::Events>,
    pub(crate) history_error: Option<crate::error::ApiError>,
    pub api: Api,
    pub deepseek: bool,
    pub include_usage: bool,
    pub require_measured_usage: bool,
    pub native: bool,
    pub cache_writes: Option<super::cache_usage::CacheWrites>,
    pub kimi_router_chat: bool,
    pub kimi_summary: bool,
    pub max_bytes: usize,
    pub response_metadata: Map<String, Value>,
    pub response_echo: Option<crate::protocol::responses::ResponseEcho>,
    pub reasoning_session: Option<super::reasoning_tokens::Session>,
    pub legacy_chat: Option<super::legacy_chat::LegacyChatStream>,
    pub completed_response: Option<Value>,
    completed_bytes: usize,
    pub terminal: bool,
    pub failed: bool,
    pub failure_reason: Option<Value>,
    pub has_content: bool,
    pub accounting: crate::transport::ledger::Usage,
    pending: Frames,
    held: Vec<(String, Value)>,
    held_bytes: usize,
    usage: Option<Value>,
    started: bool,
    active_choices: HashSet<u64>,
    finished_choices: HashSet<u64>,
    message_stopped: bool,
    message_seen: bool,
    message_blocks: super::message_blocks::MessageBlocks,
    forced_tool_intro: Option<super::message_blocks::ToolIntro>,
}

impl Projector {
    pub fn new(api: Api, native: bool, deepseek: bool, include_usage: bool) -> Self {
        Self {
            api,
            native,
            kimi_router_chat: false,
            kimi_summary: false,
            deepseek,
            include_usage,
            require_measured_usage: !native,
            cache_writes: None,
            max_bytes: 64 * 1024 * 1024,
            response_metadata: Map::new(),
            response_echo: None,
            response_progress: None,
            reasoning_session: None,
            legacy_chat: None,
            completed_response: None,
            completed_bytes: 0,
            terminal: false,
            failed: false,
            failure_reason: None,
            has_content: false,
            accounting: Default::default(),
            pending: Frames::default(),
            held: Vec::new(),
            held_bytes: 0,
            usage: None,
            signals: Signals::default(),
            history: None,
            history_error: None,
            started: false,
            active_choices: HashSet::new(),
            finished_choices: HashSet::new(),
            message_stopped: false,
            message_seen: false,
            message_blocks: Default::default(),
            forced_tool_intro: None,
        }
    }
    pub fn enable_forced_tool_intro(&mut self) {
        self.forced_tool_intro = Some(Default::default());
    }
    pub fn buffered(&self) -> usize {
        self.pending.len()
            + self
                .history
                .as_ref()
                .map_or(0, crate::history::events::Events::buffered)
            + self.held_bytes
            + self.message_blocks.buffered()
            + self
                .reasoning_session
                .as_ref()
                .map_or(0, super::reasoning_tokens::Session::buffered)
            + self
                .legacy_chat
                .as_ref()
                .map_or(0, super::legacy_chat::LegacyChatStream::buffered)
            + self
                .completed_response
                .as_ref()
                .map_or(0, |_| self.completed_bytes)
    }
    fn hold(&mut self, event: &str, value: Value) -> Result<()> {
        self.held_bytes += 8
            + if event.is_empty() { 0 } else { 8 + event.len() }
            + if value == "[DONE]" {
                6
            } else {
                super::sse::json_len(&value)
            };
        if self.held_bytes > self.max_bytes {
            return fail("unmeasured stream exceeded buffer limit");
        }
        self.held.push((event.into(), value));
        Ok(())
    }
    pub(crate) fn frame_limit(&self) -> usize {
        self.max_bytes
    }
    pub fn feed(&mut self, chunk: &[u8], final_chunk: bool) -> Result<Vec<u8>> {
        let mut pending = std::mem::take(&mut self.pending);
        let result = pending.feed(
            chunk,
            Framing::Normalized,
            self.max_bytes,
            || ProtocolFailure("backend event exceeded buffer limit"),
            |frame| self.frame(frame),
        );
        self.pending = pending;
        let out = result?;
        if final_chunk && (!self.pending.is_blank() || !self.terminal) {
            return fail("backend stream ended without a valid terminal");
        }
        Ok(out)
    }
    fn frame(&mut self, raw: &[u8]) -> Result<Vec<u8>> {
        let raw = std::str::from_utf8(raw).map_err(|_| ProtocolFailure("invalid event UTF-8"))?;
        let mut event = "";
        let mut data = Vec::new();
        let mut metadata = Vec::new();
        for line in raw.split('\n') {
            if let Some(s) = line.strip_prefix("event:") {
                event = s.trim();
            } else if let Some(s) = line.strip_prefix("data:") {
                data.push(s.trim_start_matches(' '));
            }
            if line.starts_with(':')
                || line.starts_with("id:")
                || line.starts_with("retry:")
                || matches!(line, "id" | "retry")
            {
                metadata.push(line);
            }
        }
        let value = if data.is_empty() {
            None
        } else {
            let text = data.join("\n");
            Some(if text == "[DONE]" {
                json!(text)
            } else {
                serde_json::from_str(&text).map_err(|_| ProtocolFailure("invalid event JSON"))?
            })
        };
        self.project_value(event, value, metadata)
    }
    pub(crate) fn project_value(
        &mut self,
        event: &str,
        value: Option<Value>,
        metadata: Vec<&str>,
    ) -> Result<Vec<u8>> {
        let has_data = value.is_some();
        let mut result = if let Some(mut value) = value {
            if self.api == Api::Chat
                && let Some(writes) = self.cache_writes
            {
                writes.project_chat(&mut value);
            }
            if value["choices"].as_array().is_some_and(|a| {
                a.iter().any(|c| {
                    let d = &c["delta"];
                    ["content", "reasoning", "reasoning_content"]
                        .iter()
                        .any(|k| d[*k].as_str().is_some_and(|s| !s.is_empty()))
                        || d["tool_calls"].as_array().is_some_and(|v| !v.is_empty())
                })
            }) || value["type"].as_str().is_some_and(|t| {
                t == "content_block_delta"
                    || t.ends_with(".delta")
                        && value["delta"].as_str().is_some_and(|s| !s.is_empty())
            }) {
                self.has_content = true;
            }
            self.signals.observe(&value);
            self.accounting.observe(&value, self.api);
            if let Some(legacy) = &mut self.legacy_chat {
                legacy
                    .project_chunk(&mut value)
                    .map_err(|_| ProtocolFailure("unrepresentable legacy Chat function call"))?;
            }
            if let Some(session) = &mut self.reasoning_session {
                session
                    .event(&mut value)
                    .map_err(|_| ProtocolFailure("invalid encrypted reasoning projection"))?;
            }
            if self.api == Api::Messages {
                let frames =
                    self.message_blocks
                        .push(event, value, metadata.join("\n"), self.max_bytes)?;
                let mut output = Vec::new();
                for (name, mut value, prefix) in frames {
                    if let Some(intro) = self.forced_tool_intro.as_mut()
                        && let Some(before) = intro.project(&mut value)?
                    {
                        // The opening message may still be waiting for measured usage.
                        // Insertions must pass through exactly the same queue as upstream events.
                        for item in before {
                            let kind = item["type"].as_str().unwrap().to_owned();
                            output.extend(self.event(&kind, item)?);
                        }
                    }
                    let result = self.event(&name, value)?;
                    if self.native && !prefix.is_empty() && !result.is_empty() {
                        output.extend_from_slice(prefix.as_bytes());
                        output.push(b'\n');
                    }
                    output.extend(result);
                }
                return Ok(output);
            }
            if self.api == Api::Responses {
                if let Some(response) = value.get_mut("response") {
                    responses_usage(response);
                }
                if self.kimi_summary {
                    super::kimi_summary::event(&mut value);
                }
            }
            let projected_event = if self.kimi_summary && !event.is_empty() {
                value["type"].as_str().unwrap_or(event).to_owned()
            } else {
                event.to_owned()
            };
            self.event(&projected_event, value)?
        } else {
            Vec::new()
        };
        if self.native && !metadata.is_empty() && (!result.is_empty() || !has_data) {
            let mut prefix = metadata.join("\n").into_bytes();
            prefix.push(b'\n');
            if result.is_empty() {
                prefix.push(b'\n')
            } else {
                prefix.append(&mut result)
            };
            result = prefix;
        }
        if let Some(history) = &mut self.history {
            return history.emit(result).map_err(|err| {
                self.history_error = Some(err);
                ProtocolFailure("history buffer exceeded")
            });
        }
        Ok(result)
    }
    fn history_event(&mut self, value: &mut Value) -> Result<()> {
        if let Some(history) = &mut self.history {
            history.project_event(value).map_err(|err| {
                self.history_error = Some(err);
                ProtocolFailure("invalid history event")
            })?;
        }
        Ok(())
    }

    fn project_response_fields(&self, value: &mut Value) {
        if let Some(response) = value.get_mut("response").filter(|v| v.is_object()) {
            for (key, metadata) in &self.response_metadata {
                response[key] = metadata.clone();
            }
            if let Some(echo) = &self.response_echo {
                echo.project(response);
            }
            fix_created(response);
        }
    }

    pub(crate) fn enable_response_failed(&mut self, model: &str) {
        self.response_progress = Some(ResponseProgress {
            model: model.to_owned(),
            ..Default::default()
        });
    }

    pub(crate) fn delivered(&mut self) {
        if let Some(progress) = &mut self.response_progress {
            progress.delivered = progress.next;
        }
    }

    pub(crate) fn stream_failure(&self, code: &str) -> Vec<u8> {
        let error = super::errors::stream_failure(self.api, code);
        let Some(p) = &self.response_progress else {
            return encode_event(if self.api == Api::Chat { "" } else { "error" }, &error);
        };
        self.failed_response(p, p.delivered, error)
    }

    fn failed_response(&self, p: &ResponseProgress, sequence: u64, error: Value) -> Vec<u8> {
        let id =
            p.id.clone()
                .unwrap_or_else(|| format!("resp_{}", uuid::Uuid::new_v4().simple()));
        let created = p.created_at.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
        });
        let mut value = json!({
            "type":"response.failed", "sequence_number":sequence,
            "response":{
                "object":"response", "id":id, "created_at":created, "model":p.model,
                "status":"failed", "output":[], "usage":null, "incomplete_details":null,
                "error":{"code":error["code"], "message":error["message"]},
                "metadata":{}, "tools":[], "tool_choice":"auto", "parallel_tool_calls":true,
                "instructions":null, "store":false
            }
        });
        self.project_response_fields(&mut value);
        if let Some(history) = &self.history {
            // Use the already assigned public id. Never persist a failed turn.
            let _ = history.turn.project(&mut value["response"]);
        }
        encode_event("response.failed", &value)
    }

    fn fail_event(&mut self, event: &str, mut value: Value) -> Result<Vec<u8>> {
        self.failure_reason = Some(super::failure_reason::upstream(&value, self.api));
        if self.api == Api::Responses {
            self.project_response_fields(&mut value);
        }
        sanitize_api_event(&mut value, self.api);
        self.failed = true;
        self.terminal = true;
        self.history_event(&mut value)?;
        if let Some(p) = &self.response_progress
            && value["type"] != "response.failed"
        {
            return Ok(self.failed_response(
                p,
                p.next,
                super::errors::neutral_stream_error(self.api),
            ));
        }
        Ok(encode_event(event, &value))
    }

    fn event(&mut self, event: &str, mut value: Value) -> Result<Vec<u8>> {
        if self.terminal {
            if value == "[DONE]" && (self.api != Api::Chat || self.failed) {
                return Ok(vec![]);
            }
            return fail("backend emitted events after terminal");
        }
        if value == "[DONE]" {
            if self.api != Api::Chat
                || self.finished_choices.is_empty()
                || !self.active_choices.is_empty()
            {
                return fail("chat ended without finished choices");
            }
            if self.native {
                self.terminal = true;
                return Ok(encode_event(event, &value));
            }
            if self.api != Api::Chat || self.held.is_empty() || self.usage.is_none() {
                return fail("chat ended without measured terminal");
            }
            let usage = measured_usage(self.usage.as_ref().unwrap(), self.api, self.deepseek)?;
            let last = self.held.len() - 1;
            let mut result = Vec::new();
            for (i, (name, terminal)) in self.held.iter_mut().enumerate() {
                terminal.as_object_mut().unwrap().remove("usage");
                if self.deepseek && i == last {
                    terminal["usage"] = usage.clone();
                } else if self.include_usage {
                    terminal["usage"] = Value::Null;
                }
                result.extend(encode_event(name, terminal));
            }
            if !self.deepseek && self.include_usage {
                let mut terminal = self.held[last].1.clone();
                terminal["choices"] = json!([]);
                terminal["usage"] = usage;
                result.extend(encode_event("", &terminal));
            }
            self.held.clear();
            self.held_bytes = 0;
            self.terminal = true;
            result.extend(encode_event("", &json!("[DONE]")));
            return Ok(result);
        }
        if !value.is_object() {
            return fail("invalid backend event");
        }
        let kind = value["type"].as_str().unwrap_or_default();
        if self.api == Api::Responses
            && matches!(kind, "response.completed" | "response.incomplete")
            && value["response"]["status"] != kind.trim_start_matches("response.")
        {
            return fail("invalid response terminal");
        }
        if is_error(&value) || value["response"]["status"] == "failed" {
            return self.fail_event(event, value);
        }
        match self.api {
            Api::Chat => {
                if !self.native && value.get("choices").is_none() && value["usage"].is_object() {
                    self.usage = Some(value["usage"].clone());
                    return Ok(vec![]);
                }
                let choices = value["choices"]
                    .as_array()
                    .ok_or(ProtocolFailure("invalid chat choices"))?;
                for choice in choices {
                    let index = choice["index"]
                        .as_u64()
                        .ok_or(ProtocolFailure("invalid chat choice index"))?;
                    if self.finished_choices.contains(&index) {
                        return fail("chat choice continued after finish");
                    }
                    let reason = &choice["finish_reason"];
                    if reason.is_null() {
                        self.active_choices.insert(index);
                    } else if reason.as_str().is_some_and(|s| !s.is_empty()) {
                        self.finished_choices.insert(index);
                        self.active_choices.remove(&index);
                    } else {
                        return fail("invalid chat finish reason");
                    }
                }
                if self.kimi_router_chat {
                    kimi_chat_cache(&mut value);
                }
            }
            Api::Messages => {
                if kind == "message_start" {
                    if self.message_seen || !value["message"].is_object() {
                        return fail("invalid message_start");
                    }
                    self.message_seen = true;
                } else if kind != "ping" && !self.message_seen {
                    return fail("missing message_start");
                }
                if kind == "message_delta" {
                    let reason = &value["delta"]["stop_reason"];
                    if !reason.is_null() {
                        if !reason.as_str().is_some_and(|s| !s.is_empty()) {
                            return fail("invalid message stop reason");
                        }
                        self.message_stopped = true;
                    }
                }
                if kind == "message_stop" && !self.message_stopped {
                    return fail("message ended without stop reason");
                }
                if kind == "message_stop" && self.native {
                    self.terminal = true;
                }
            }
            Api::Responses => {
                self.project_response_fields(&mut value);
                if let Some(response) = value.get_mut("response").filter(|v| v.is_object())
                    && !self.native
                    && !response["usage"].is_null()
                    && self.require_measured_usage
                {
                    response["usage"] = measured_usage(&response["usage"], self.api, false)?;
                }
                if matches!(
                    value["type"].as_str(),
                    Some("response.completed" | "response.incomplete")
                ) {
                    if !self.native && self.require_measured_usage {
                        project_response(&mut value["response"], self.api, false)?;
                    }
                    if self.history.is_none() {
                        self.completed_bytes = super::sse::json_len(&value["response"]);
                        self.completed_response = Some(value["response"].clone());
                    }
                    self.terminal = true;
                }
                self.history_event(&mut value)?;
                if let Some(p) = &mut self.response_progress {
                    p.next = value["sequence_number"]
                        .as_u64()
                        .unwrap_or(p.next)
                        .saturating_add(1);
                    if value["type"] == "response.created" {
                        let response = &value["response"];
                        p.id = response["id"]
                            .as_str()
                            .filter(|id| id.len() <= 256)
                            .map(str::to_owned);
                        p.created_at = response["created_at"].as_i64();
                        if let Some(model) = response["model"].as_str().filter(|s| s.len() <= 256) {
                            model.clone_into(&mut p.model);
                        }
                    }
                }
                return Ok(encode_event(event, &value));
            }
            Api::CountTokens => return fail("count_tokens cannot stream"),
        }
        if self.native {
            return Ok(encode_event(event, &value));
        }
        if self.api == Api::Chat {
            if value["usage"].is_object() {
                self.usage = Some(value["usage"].clone());
            }
            let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) else {
                return Ok(vec![]);
            };
            if choices.is_empty() {
                return Ok(vec![]);
            }
            let mut ends = Vec::new();
            let mut live = Vec::new();
            for mut choice in std::mem::take(choices) {
                reasoning_fields(choice.get_mut("delta"), self.deepseek);
                if choice["finish_reason"].is_null() {
                    live.push(choice)
                } else {
                    ends.push(choice)
                }
            }
            if !ends.is_empty() {
                let mut terminal = value.clone();
                terminal["choices"] = json!(ends);
                self.hold(event, terminal)?;
            }
            if live.is_empty() {
                return Ok(vec![]);
            }
            value["choices"] = json!(live);
            value.as_object_mut().unwrap().remove("usage");
            if self.include_usage {
                value["usage"] = Value::Null;
            }
            return Ok(encode_event(event, &value));
        }
        let kind = value["type"].as_str().unwrap_or_default().to_owned();
        if self.deepseek && matches!(kind.as_str(), "message_start" | "message_delta") {
            stop_fields(
                &mut value[if kind == "message_start" {
                    "message"
                } else {
                    "delta"
                }],
            )?;
        }
        let measured = if kind == "message_start" {
            &value["message"]["usage"]
        } else {
            &value["usage"]
        };
        if measured.is_object() {
            self.usage = Some(measured_usage(measured, Api::Messages, self.deepseek)?);
        }
        if !self.started {
            self.hold(event, value)?;
            let Some(usage) = self.usage.as_ref() else {
                return Ok(vec![]);
            };
            if self
                .held
                .first()
                .is_none_or(|(_, v)| v["type"] != "message_start")
            {
                return fail("missing message_start");
            }
            self.held[0].1["message"]["usage"] = usage.clone();
            self.started = true;
            let mut result = Vec::new();
            self.held_bytes = 0;
            for (name, mut item) in std::mem::take(&mut self.held) {
                if item["type"] == "content_block_delta" {
                    item.as_object_mut().unwrap().remove("usage");
                } else if item["type"] == "message_delta" {
                    item["usage"] = usage.clone();
                }
                result.extend(encode_event(&name, &item));
            }
            return Ok(result);
        }
        if kind == "content_block_delta" {
            value.as_object_mut().unwrap().remove("usage");
        }
        if kind == "message_delta"
            && let Some(usage) = &self.usage
        {
            value["usage"] = usage.clone();
        }
        if kind == "message_stop" {
            if self.usage.is_none() {
                return fail("message ended without measured usage");
            }
            self.terminal = true;
        }
        Ok(encode_event(event, &value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::responses::ResponseEcho;

    #[test]
    fn deepseek_stream_failure_uses_the_public_response_and_delivered_sequence() {
        let mut projector = Projector::new(Api::Responses, false, true, false);
        projector.enable_response_failed("deepseek-v4.1-flash-1214");
        let created = json!({"type":"response.created","sequence_number":0,
            "response":{"id":"resp_public","created_at":42.0,"model":"deepseek-v4.1-flash-1214"}});
        projector
            .feed(&encode_event("response.created", &created), false)
            .unwrap();
        projector.delivered();
        let unsent = json!({"type":"response.in_progress","sequence_number":1});
        projector
            .feed(&encode_event("response.in_progress", &unsent), false)
            .unwrap();
        let wire =
            String::from_utf8(projector.stream_failure("responses_compatibility_error")).unwrap();
        assert!(wire.starts_with("event: response.failed\n"));
        let event: Value =
            serde_json::from_str(wire.lines().find_map(|s| s.strip_prefix("data: ")).unwrap())
                .unwrap();
        assert_eq!(event["sequence_number"], 1);
        let response = &event["response"];
        assert_eq!(response["status"], "failed");
        assert_eq!(response["id"], "resp_public");
        assert_eq!(response["created_at"], 42);
        assert_eq!(response["model"], created["response"]["model"]);
        assert_eq!(response["error"]["code"], "server_error");
        assert_eq!(response["output"], json!([]));
        assert!(projector.completed_response.is_none());
        let legacy = Projector::new(Api::Responses, false, false, false);
        assert!(
            legacy
                .stream_failure("upstream_timeout")
                .starts_with(b"event: error\n")
        );
    }

    #[test]
    fn deepseek_converts_bare_upstream_error_to_one_sanitized_terminal() {
        let mut projector = Projector::new(Api::Responses, false, true, false);
        projector.enable_response_failed("deepseek-v4.1-flash-1017");
        let event = json!({"type":"error","code":"server_error","message":"PRIVATE_DETAIL"});
        let wire = String::from_utf8(
            projector
                .feed(&encode_event("error", &event), true)
                .unwrap(),
        )
        .unwrap();
        assert!(wire.starts_with("event: response.failed\n"));
        assert!(!wire.contains("PRIVATE_DETAIL"));
        assert!(!wire.contains("response.completed"));
        assert!(projector.failed && projector.terminal);
    }

    #[test]
    fn failed_responses_echo_request_controls_and_remain_failed() {
        let event = json!({
            "type":"response.failed",
            "response":{
                "status":"failed", "created_at":42.0, "store":true,
                "temperature":0.1, "top_p":1.0,
                "reasoning":{"effort":"high","summary":"auto"},
                "usage":{},
                "error":{"code":"server_error","message":"private backend detail"}
            }
        });
        let wire = encode_event("response.failed", &event);
        for native in [false, true] {
            let mut projector = Projector::new(Api::Responses, native, true, false);
            projector.response_echo = Some(ResponseEcho::capture(&json!({
                "temperature":0.4, "top_p":0.9, "reasoning":{"effort":"medium"}
            })));
            projector
                .response_metadata
                .insert("store".into(), json!(false));
            let output = String::from_utf8(projector.feed(&wire, true).unwrap()).unwrap();
            assert!(output.starts_with("event: response.failed\n"));
            let data = output
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            let value: Value = serde_json::from_str(data).unwrap();
            let response = &value["response"];
            assert_eq!(response["status"], "failed");
            assert_eq!(response["created_at"].as_i64(), Some(42));
            assert_eq!(response["store"], false);
            assert_eq!(response["temperature"], 0.4);
            assert_eq!(response["top_p"], 0.9);
            assert_eq!(
                response["reasoning"],
                json!({"effort":"medium","summary":"auto"})
            );
            assert!(response["error"]["message"].is_string());
            assert!(!output.contains("private backend detail"));
            assert_eq!(response["usage"], event["response"]["usage"]);
            assert!(projector.failed && projector.terminal);
            assert!(projector.failure_reason.is_some());
            assert!(projector.completed_response.is_none());
        }
    }

    #[test]
    fn legacy_call_retains_id_until_finish_and_accepts_an_empty_argument_fragment() {
        let mut projector = Projector::new(Api::Chat, true, true, false);
        projector.legacy_chat = Some(Default::default());
        let id = "a".repeat(4096);
        let start = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":id,"type":"function","function":{"name":"lookup"}
        }]}}]});
        projector.feed(&encode_event("", &start), false).unwrap();
        let active_bytes = projector.buffered();
        assert!(active_bytes >= 4096);

        let finish = json!({"choices":[{"index":0,"finish_reason":"tool_calls",
            "delta":{"tool_calls":[{"index":0,"function":{"arguments":""}}]}}]});
        let output = projector.feed(&encode_event("", &finish), false).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(r#""finish_reason":"function_call""#));
        assert!(output.contains(r#""function_call":{"arguments":""}"#));
        assert!((1..active_bytes).contains(&projector.buffered()));
        let done = encode_event("", &json!("[DONE]"));
        assert_eq!(projector.feed(&done, true).unwrap(), done);
        assert_eq!(projector.buffered(), 0);
    }
}
