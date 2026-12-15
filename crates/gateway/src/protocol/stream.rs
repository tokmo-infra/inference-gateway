//! Bounded incremental framing and protocol-owned response projection.
use super::{
    Api,
    errors::{sanitize_event, truthy},
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ProtocolFailure(pub &'static str);
type Result<T> = std::result::Result<T, ProtocolFailure>;
fn fail<T>(message: &'static str) -> Result<T> {
    Err(ProtocolFailure(message))
}
fn field<'a>(v: &'a Value, name: &str) -> &'a Value {
    v.get(name).unwrap_or(&Value::Null)
}
fn count(v: &Value) -> Result<u64> {
    v.as_u64()
        .ok_or(ProtocolFailure("missing or invalid measured usage"))
}

/// Some Kimi Chat responses put the measured hit count directly in usage.
/// OpenAI consumers read prompt_tokens_details; keep the native field too.
pub fn kimi_chat_cache(value: &mut Value) {
    let Some(usage) = value.get_mut("usage").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(cached) = usage.get("cached_tokens").and_then(Value::as_u64) else {
        return;
    };
    let Some(prompt) = usage.get("prompt_tokens").and_then(Value::as_u64) else {
        return;
    };
    if cached > prompt
        || [
            usage.get("prompt_cache_hit_tokens"),
            usage
                .get("input_tokens_details")
                .and_then(|v| v.get("cached_tokens")),
        ]
        .into_iter()
        .flatten()
        .any(|v| !v.is_null() && v.as_u64() != Some(cached))
    {
        return;
    }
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
            count(usage.get(name).unwrap_or(&Value::Null))?;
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
        let input = count(usage.get(prompt).unwrap_or(&Value::Null))?;
        let generated = count(usage.get(output).unwrap_or(&Value::Null))?;
        let cached = count(
            usage
                .get(&format!("{prompt}_details"))
                .and_then(|v| v.get("cached_tokens"))
                .unwrap_or(&Value::Null),
        )?;
        let total = count(usage.get("total_tokens").unwrap_or(&Value::Null))?;
        if cached > input || input.checked_add(generated) != Some(total) {
            return fail("inconsistent measured usage");
        }
        if deepseek && api == Api::Chat {
            usage.insert("prompt_cache_hit_tokens".into(), json!(cached));
            usage.insert("prompt_cache_miss_tokens".into(), json!(input - cached));
        }
    }
    for name in ["completion_tokens_details", "output_tokens_details"] {
        if let Some(details) = usage.get_mut(name).and_then(Value::as_object_mut) {
            if details.get("reasoning_tokens").is_none_or(Value::is_null) {
                details.remove("reasoning_tokens");
                if details.is_empty() {
                    usage.remove(name);
                }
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
    {
        if number.is_finite() && number >= i64::MIN as f64 && number <= i64::MAX as f64 {
            value["created_at"] = json!(number as i64);
        }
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

pub fn project_response(value: &mut Value, api: Api, deepseek: bool) -> Result<()> {
    if !value.is_object() || value.get("error").is_some_and(truthy) {
        return fail("invalid backend response");
    }
    value["usage"] = measured_usage(field(value, "usage"), api, deepseek)?;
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

pub struct Projector {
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
    pub terminal: bool,
    pub failed: bool,
    pub failure_reason: Option<Value>,
    pub has_content: bool,
    pub accounting: crate::transport::ledger::Usage,
    pending: Vec<u8>,
    scan: usize,
    held: Vec<(String, Value)>,
    held_bytes: usize,
    usage: Option<Value>,
    started: bool,
    active_choices: HashSet<u64>,
    finished_choices: HashSet<u64>,
    message_stopped: bool,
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
            reasoning_session: None,
            legacy_chat: None,
            completed_response: None,
            terminal: false,
            failed: false,
            failure_reason: None,
            has_content: false,
            accounting: Default::default(),
            pending: Vec::new(),
            scan: 0,
            held: Vec::new(),
            held_bytes: 0,
            usage: None,
            started: false,
            active_choices: HashSet::new(),
            finished_choices: HashSet::new(),
            message_stopped: false,
            message_blocks: Default::default(),
            forced_tool_intro: None,
        }
    }
    pub fn enable_forced_tool_intro(&mut self) {
        self.forced_tool_intro = Some(Default::default());
    }
    pub fn buffered(&self) -> usize {
        self.pending.len()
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
                .map_or(0, |v| serde_json::to_vec(v).map_or(0, |s| s.len()))
    }
    fn hold(&mut self, event: &str, value: Value) -> Result<()> {
        self.held_bytes += encode_event(event, &value).len();
        if self.held_bytes > self.max_bytes {
            return fail("unmeasured stream exceeded buffer limit");
        }
        self.held.push((event.into(), value));
        Ok(())
    }
    pub fn feed(&mut self, chunk: &[u8], final_chunk: bool) -> Result<Vec<u8>> {
        // Normalize split CRLF without rescanning/copying the entire pending event.
        for &byte in chunk {
            if byte == b'\n' && self.pending.last() == Some(&b'\r') {
                self.pending.pop();
                self.scan = self.scan.min(self.pending.len().saturating_sub(1));
            }
            self.pending.push(byte);
        }
        if self.pending.len() > self.max_bytes {
            return fail("backend event exceeded buffer limit");
        }
        let mut output = Vec::new();
        let mut consumed = 0;
        while self.scan + 1 < self.pending.len() {
            if self.pending[self.scan..self.scan + 2] == *b"\n\n" {
                let frame = self.pending[consumed..self.scan].to_vec();
                output.extend(self.frame(&frame)?);
                self.scan += 2;
                consumed = self.scan;
            } else {
                self.scan += 1;
            }
        }
        if consumed > 0 {
            self.pending.drain(..consumed);
            self.scan -= consumed;
        }
        if final_chunk && (self.pending.iter().any(|b| !b.is_ascii_whitespace()) || !self.terminal)
        {
            return fail("backend stream ended without a valid terminal");
        }
        Ok(output)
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
                if !super::public_ids::contains_address(line) {
                    metadata.push(line);
                }
            }
        }
        let has_data = !data.is_empty();
        let mut result = if has_data {
            let text = data.join("\n");
            let mut value: Value = if text == "[DONE]" {
                json!(text)
            } else {
                serde_json::from_str(&text).map_err(|_| ProtocolFailure("invalid event JSON"))?
            };
            super::public_ids::project(&mut value);
            if self.api == Api::Chat {
                if let Some(writes) = self.cache_writes {
                    writes.project_chat(&mut value);
                }
            }
            if value
                .get("choices")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter().any(|c| {
                        let d = &c["delta"];
                        ["content", "reasoning", "reasoning_content"]
                            .iter()
                            .any(|k| d[*k].as_str().is_some_and(|s| !s.is_empty()))
                            || d["tool_calls"].as_array().is_some_and(|v| !v.is_empty())
                    })
                })
                || value.get("type").and_then(Value::as_str).is_some_and(|t| {
                    t == "content_block_delta"
                        || t.ends_with(".delta")
                            && value["delta"].as_str().is_some_and(|s| !s.is_empty())
                })
            {
                self.has_content = true;
            }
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
                    if let Some(intro) = self.forced_tool_intro.as_mut() {
                        if let Some(before) = intro.project(&mut value)? {
                            // The opening message may still be waiting for measured usage.
                            // Insertions must pass through exactly the same queue as upstream events.
                            for item in before {
                                let kind = item["type"].as_str().unwrap().to_owned();
                                output.extend(if self.native { self.native_event(&kind, item)? } else { self.event(&kind, item)? });
                            }
                        }
                    }
                    let result = if self.native {
                        self.native_event(&name, value)?
                    } else {
                        self.event(&name, value)?
                    };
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
            if self.native {
                self.native_event(&projected_event, value)?
            } else {
                self.event(&projected_event, value)?
            }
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
        Ok(result)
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

    fn fail_event(&mut self, event: &str, mut value: Value) -> Vec<u8> {
        self.failure_reason = Some(super::failure_reason::upstream(&value, self.api));
        if self.api == Api::Responses {
            self.project_response_fields(&mut value);
        }
        sanitize_event(&mut value);
        self.failed = true;
        self.terminal = true;
        encode_event(event, &value)
    }

    fn event(&mut self, event: &str, mut value: Value) -> Result<Vec<u8>> {
        if self.terminal {
            if value == "[DONE]" && (self.api != Api::Chat || self.failed) {
                return Ok(vec![]);
            }
            return fail("backend emitted events after terminal");
        }
        if value == "[DONE]" {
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
        if value.get("error").is_some_and(truthy)
            || matches!(
                field(&value, "type").as_str(),
                Some("error" | "response.failed")
            )
        {
            return Ok(self.fail_event(event, value));
        }
        if self.api == Api::Chat {
            if field(&value, "usage").is_object() {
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
                if field(&choice, "finish_reason").is_null() {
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
        if self.api == Api::Responses {
            self.project_response_fields(&mut value);
            if let Some(response) = value.get_mut("response").filter(|v| v.is_object()) {
                if !field(response, "usage").is_null() && self.require_measured_usage {
                    response["usage"] = measured_usage(&response["usage"], self.api, false)?;
                }
            }
            if matches!(
                field(&value, "type").as_str(),
                Some("response.completed" | "response.incomplete")
            ) {
                if self.require_measured_usage {
                    project_response(&mut value["response"], self.api, false)?;
                }
                self.completed_response = Some(value["response"].clone());
                self.terminal = true;
            }
            return Ok(encode_event(event, &value));
        }
        let kind = field(&value, "type")
            .as_str()
            .unwrap_or_default()
            .to_owned();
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
            field(field(&value, "message"), "usage")
        } else {
            field(&value, "usage")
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
                .is_none_or(|(_, v)| field(v, "type") != "message_start")
            {
                return fail("missing message_start");
            }
            self.held[0].1["message"]["usage"] = usage.clone();
            self.started = true;
            let mut result = Vec::new();
            self.held_bytes = 0;
            for (name, mut item) in std::mem::take(&mut self.held) {
                if field(&item, "type") == "content_block_delta" {
                    item.as_object_mut().unwrap().remove("usage");
                } else if field(&item, "type") == "message_delta" {
                    item["usage"] = usage.clone();
                }
                result.extend(encode_event(&name, &item));
            }
            return Ok(result);
        }
        if kind == "content_block_delta" {
            value.as_object_mut().unwrap().remove("usage");
        }
        if kind == "message_delta" {
            if let Some(usage) = &self.usage {
                value["usage"] = usage.clone();
            }
        }
        if kind == "message_stop" {
            if self.usage.is_none() {
                return fail("message ended without measured usage");
            }
            self.terminal = true;
        }
        Ok(encode_event(event, &value))
    }

    fn native_event(&mut self, event: &str, mut value: Value) -> Result<Vec<u8>> {
        if self.terminal {
            if value == "[DONE]" && self.failed {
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
            self.terminal = true;
            return Ok(encode_event(event, &value));
        }
        if !value.is_object() {
            return fail("invalid backend event");
        }
        let kind = field(&value, "type")
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if value.get("error").is_some_and(truthy)
            || field(&value, "object") == "error"
            || matches!(kind.as_str(), "error" | "response.failed")
            || field(field(&value, "response"), "status") == "failed"
        {
            return Ok(self.fail_event(event, value));
        }
        match self.api {
            Api::Chat => {
                if self.kimi_router_chat {
                    kimi_chat_cache(&mut value);
                }
                let choices = value
                    .get("choices")
                    .and_then(Value::as_array)
                    .ok_or(ProtocolFailure("invalid chat choices"))?;
                for choice in choices {
                    let index = field(choice, "index")
                        .as_u64()
                        .ok_or(ProtocolFailure("invalid chat choice index"))?;
                    if self.finished_choices.contains(&index) {
                        return fail("chat choice continued after finish");
                    }
                    let reason = field(choice, "finish_reason");
                    if reason.is_null() {
                        self.active_choices.insert(index);
                    } else if reason.as_str().is_some_and(|s| !s.is_empty()) {
                        self.finished_choices.insert(index);
                        self.active_choices.remove(&index);
                    } else {
                        return fail("invalid chat finish reason");
                    }
                }
            }
            Api::Responses => {
                self.project_response_fields(&mut value);
                if matches!(kind.as_str(), "response.completed" | "response.incomplete") {
                    if field(field(&value, "response"), "status")
                        != kind.trim_start_matches("response.")
                    {
                        return fail("invalid response terminal");
                    }
                    self.completed_response = Some(value["response"].clone());
                    self.terminal = true;
                }
            }
            Api::Messages => {
                if kind == "message_start" {
                    if self.started || !field(&value, "message").is_object() {
                        return fail("invalid message_start");
                    }
                    self.started = true;
                } else if kind != "ping" && !self.started {
                    return fail("missing message_start");
                }
                if kind == "message_delta" {
                    let reason = field(field(&value, "delta"), "stop_reason");
                    if !reason.is_null() {
                        if !reason.as_str().is_some_and(|s| !s.is_empty()) {
                            return fail("invalid message stop reason");
                        }
                        self.message_stopped = true;
                    }
                }
                if kind == "message_stop" {
                    if !self.message_stopped {
                        return fail("message ended without stop reason");
                    }
                    self.terminal = true;
                }
            }
            Api::CountTokens => return fail("count_tokens cannot stream"),
        }
        Ok(encode_event(event, &value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::responses::ResponseEcho;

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
