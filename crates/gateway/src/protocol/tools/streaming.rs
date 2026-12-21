use super::*;
use crate::protocol::sse::{Frames, Framing};
use std::collections::VecDeque;
const MAX_EVENT: usize = 32 * 1024 * 1024;
const MAX_TOTAL_ARGUMENTS: usize = 64 * 1024 * 1024;

struct Call {
    spec: Spec,
    item: Value,
    index: i64,
    args: String,
    final_args: Option<Vec<u8>>,
    finished: bool,
    signature: Option<Vec<u8>>,
    deferred_ready: bool,
    deferred_event: Option<Value>,
}
enum Event {
    Ready(Value),
    Deferred(String),
}
struct Queued {
    event: Event,
    metadata: Vec<String>,
    size: usize,
}

enum Output {
    Wire,
    Project(Vec<(Vec<String>, Value)>),
}
pub struct ToolStream {
    adapter: ToolAdapter,
    calls: HashMap<String, Call>,
    indices: HashMap<i64, String>,
    argument_bytes: usize,
    sequence: u64,
    terminal: bool,
    closed: bool,
    held: VecDeque<Queued>,
    held_bytes: usize,
    pending: Frames,
}
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(obj) => {
            let sorted: std::collections::BTreeMap<_, _> =
                obj.iter().map(|(k, v)| (k.clone(), canonical(v))).collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        _ => value.clone(),
    }
}
fn signature(item: &Value) -> Vec<u8> {
    let mut parts = serde_json::Map::new();
    for key in [
        "type",
        "id",
        "call_id",
        "name",
        "namespace",
        "arguments",
        "input",
        "action",
    ] {
        if let Some(v) = item.get(key) {
            parts.insert(key.into(), v.clone());
        }
    }
    Sha256::digest(serde_json::to_vec(&canonical(&Value::Object(parts))).unwrap()).to_vec()
}

impl ToolStream {
    pub fn buffered(&self) -> usize {
        self.pending.len() + self.held_bytes + self.argument_bytes
    }
    pub fn new(adapter: ToolAdapter) -> Self {
        Self {
            adapter,
            calls: HashMap::new(),
            indices: HashMap::new(),
            argument_bytes: 0,
            sequence: 0,
            terminal: false,
            closed: false,
            held: VecDeque::new(),
            held_bytes: 0,
            pending: Frames::default(),
        }
    }
    fn start_call(&mut self, event: &Value) -> Result<Option<String>> {
        let item = &event["item"];
        if item["type"] != "function_call" {
            return Ok(None);
        }
        let alias = item["name"].as_str().unwrap_or_default();
        let Some(spec) = self.adapter.specs.get(alias) else {
            if alias.starts_with("rt_") && !self.adapter.plain.contains(alias) {
                return Err(bad_stream());
            }
            return Ok(None);
        };
        if !self.adapter.active.contains(alias) {
            return Err(bad_stream());
        }
        let id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(bad_stream)?
            .to_owned();
        let index = event["output_index"].as_i64().ok_or_else(bad_stream)?;
        if self.calls.contains_key(&id)
            || self.indices.contains_key(&index)
            || self.calls.len() >= 256
        {
            return Err(bad_stream());
        }
        let mut item = item.clone();
        item.as_object_mut().unwrap().remove("arguments");
        self.calls.insert(
            id.clone(),
            Call {
                spec: spec.clone(),
                item,
                index,
                args: String::new(),
                final_args: None,
                finished: false,
                signature: None,
                deferred_ready: false,
                deferred_event: None,
            },
        );
        self.indices.insert(index, id.clone());
        Ok(Some(id))
    }
    fn state_id(&self, event: &Value) -> Result<Option<String>> {
        let id = event
            .get("item_id")
            .filter(|v| !v.is_null())
            .or_else(|| event.get("item").and_then(|v| v.get("id")))
            .and_then(Value::as_str);
        let index = event.get("output_index").filter(|v| !v.is_null());
        if let Some(id) = id.filter(|id| self.calls.contains_key(*id)) {
            if index.is_some_and(|i| i.as_i64() != Some(self.calls[id].index)) {
                return Err(bad_stream());
            }
            return Ok(Some(id.into()));
        }
        if index
            .and_then(Value::as_i64)
            .is_some_and(|i| self.indices.contains_key(&i))
        {
            return Err(bad_stream());
        }
        Ok(None)
    }
    fn finish_arguments(&mut self, id: &str, arguments: &Value) -> Result<Vec<Event>> {
        let text = arguments.as_str().ok_or_else(bad_stream)?;
        let state = self.calls.get_mut(id).ok_or_else(bad_stream)?;
        let digest = Sha256::digest(text.as_bytes()).to_vec();
        if let Some(expected) = &state.final_args {
            return if expected == &digest {
                Ok(vec![])
            } else {
                Err(bad_stream())
            };
        }
        if !state.args.is_empty() && state.args != text {
            return Err(bad_stream());
        }
        let value = self.adapter.decode(&state.spec, arguments)?;
        self.argument_bytes -= state.args.len();
        state.args = String::new();
        state.final_args = Some(digest);
        if state.spec.kind == "custom" {
            let mut result = Vec::new();
            if value.as_str().is_some_and(|s| !s.is_empty()) {
                result.push(Event::Ready(json!({"type":"response.custom_tool_call_input.delta","item_id":id,"output_index":state.index,"delta":value})));
            }
            result.push(Event::Ready(json!({"type":"response.custom_tool_call_input.done","item_id":id,"output_index":state.index,"input":value})));
            Ok(result)
        } else {
            let mut item = state.item.clone();
            item["arguments"] = arguments.clone();
            item["status"] = json!("in_progress");
            state.deferred_event = Some(
                json!({"type":"response.output_item.added","output_index":state.index,"item":self.adapter.restore_item(&item,false)?}),
            );
            state.deferred_ready = true;
            Ok(vec![])
        }
    }
    fn translate(&mut self, mut event: Value) -> Result<Vec<Event>> {
        if self.terminal {
            return Err(bad_stream());
        }
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        if kind == "response.output_item.added" {
            if let Some(id) = self.start_call(&event)? {
                if self.calls[&id].spec.kind == "local_shell" {
                    return Ok(vec![Event::Deferred(id)]);
                }
                event["item"] = self.adapter.restore_item(&event["item"], true)?;
            }
        } else if matches!(
            kind.as_str(),
            "response.function_call_arguments.delta" | "response.function_call_arguments.done"
        ) {
            if let Some(id) = self.state_id(&event)? {
                if matches!(self.calls[&id].spec.kind.as_str(), "custom" | "local_shell") {
                    if self.calls[&id].finished {
                        return Err(bad_stream());
                    }
                    if kind.ends_with(".delta") {
                        let delta = event["delta"].as_str().ok_or_else(bad_stream)?;
                        let state = self.calls.get_mut(&id).unwrap();
                        if state.final_args.is_some() {
                            return Err(bad_stream());
                        }
                        if state.args.len() + delta.len() > MAX_ARGUMENT
                            || self.argument_bytes + delta.len() > MAX_TOTAL_ARGUMENTS
                        {
                            return Err(bad_stream());
                        }
                        state.args.push_str(delta);
                        self.argument_bytes += delta.len();
                        return Ok(vec![]);
                    }
                    return self.finish_arguments(&id, &event["arguments"]);
                }
                if event.get("name").is_some() {
                    event["name"] = json!(self.calls[&id].spec.name);
                    if let Some(ns) = &self.calls[&id].spec.namespace {
                        event["namespace"] = json!(ns);
                    }
                }
            }
        } else if kind == "response.output_item.done" {
            let item = &event["item"];
            let id = self.state_id(&event)?;
            if id.is_none()
                && item["name"]
                    .as_str()
                    .is_some_and(|s| self.adapter.specs.contains_key(s))
            {
                return Err(bad_stream());
            }
            if let Some(id) = id {
                let state = &self.calls[&id];
                if state.finished
                    || !item.is_object()
                    || ["id", "call_id", "name", "type"]
                        .iter()
                        .any(|k| &item[k] != &state.item[k])
                {
                    return Err(bad_stream());
                }
                let mut extra = if matches!(state.spec.kind.as_str(), "custom" | "local_shell") {
                    self.finish_arguments(&id, &item["arguments"])?
                } else {
                    vec![]
                };
                event["item"] = self.adapter.restore_item(item, false)?;
                let state = self.calls.get_mut(&id).unwrap();
                state.signature = Some(signature(&event["item"]));
                state.finished = true;
                extra.push(Event::Ready(event));
                return Ok(extra);
            }
        }
        if let Some(response) = event.get_mut("response").filter(|v| v.is_object()) {
            self.adapter.restore_response(response)?;
        }
        if matches!(
            kind.as_str(),
            "response.completed" | "response.incomplete" | "response.failed" | "error"
        ) {
            if kind == "response.completed" {
                if self.calls.values().any(|s| !s.finished) {
                    return Err(bad_stream());
                }
                let output = event
                    .get("response")
                    .and_then(|v| v.get("output"))
                    .and_then(Value::as_array)
                    .ok_or_else(bad_stream)?;
                let mut seen = HashSet::new();
                for item in output {
                    if !item.is_object() {
                        return Err(bad_stream());
                    }
                    let id = item["id"].as_str().unwrap_or_default();
                    if let Some(state) = self.calls.get(id) {
                        if !seen.insert(id.to_owned())
                            || state.signature.as_ref() != Some(&signature(item))
                        {
                            return Err(bad_stream());
                        }
                    } else if matches!(
                        item["type"].as_str(),
                        Some("custom_tool_call" | "local_shell_call")
                    ) || item["type"] == "function_call" && !item["namespace"].is_null()
                    {
                        return Err(bad_stream());
                    }
                }
                if seen.len() != self.calls.len() {
                    return Err(bad_stream());
                }
            }
            self.terminal = true;
            if matches!(
                kind.as_str(),
                "response.incomplete" | "response.failed" | "error"
            ) {
                for state in self.calls.values_mut() {
                    state.deferred_ready = true;
                }
            }
        }
        Ok(vec![Event::Ready(event)])
    }
    fn encode(&mut self, mut event: Value, metadata: &[String], sink: &mut Output) -> Vec<u8> {
        let kind = event["type"].as_str().map(str::to_owned);
        if event.get("sequence_number").is_some()
            || kind.as_ref().is_some_and(|s| s.starts_with("response."))
        {
            event["sequence_number"] = json!(self.sequence);
            self.sequence += 1;
        }
        if let Output::Project(items) = sink {
            items.push((metadata.to_vec(), event));
            return Vec::new();
        }
        let mut lines = metadata.to_vec();
        if let Some(kind) = kind {
            lines.push(format!("event: {kind}"));
        }
        lines.push(format!("data: {}", serde_json::to_string(&event).unwrap()));
        (lines.join("\n") + "\n\n").into_bytes()
    }
    fn queue(
        &mut self,
        events: Vec<Event>,
        metadata: Vec<String>,
        sink: &mut Output,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for event in events {
            if self.held.is_empty()
                && let Event::Ready(value) = event
            {
                out.extend(self.encode(value, &metadata, sink));
                continue;
            }
            let size = match &event {
                Event::Deferred(_) => MAX_ARGUMENT,
                Event::Ready(v) => crate::protocol::sse::json_len(v),
            };
            self.held_bytes += size;
            if self.held_bytes > MAX_EVENT {
                return Err(bad_stream());
            }
            self.held.push_back(Queued {
                event,
                metadata: metadata.clone(),
                size,
            });
        }
        while let Some(first) = self.held.front() {
            if let Event::Deferred(id) = &first.event
                && !self.calls[id].deferred_ready
            {
                break;
            }
            let first = self.held.pop_front().unwrap();
            self.held_bytes -= first.size;
            let event = match first.event {
                Event::Ready(v) => Some(v),
                Event::Deferred(id) => self.calls.get_mut(&id).unwrap().deferred_event.take(),
            };
            if let Some(event) = event {
                out.extend(self.encode(event, &first.metadata, sink));
            }
        }
        Ok(out)
    }
    fn frame(&mut self, raw: &[u8], sink: &mut Output) -> Result<Vec<u8>> {
        let text = std::str::from_utf8(raw).map_err(|_| bad_stream())?;
        let mut data = Vec::new();
        let mut extra = Vec::new();
        for line in text.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if let Some(s) = line.strip_prefix("data:") {
                data.push(s.strip_prefix(' ').unwrap_or(s));
            } else if line == "data" {
                data.push("");
            } else if !line.starts_with("event:") {
                extra.push(line.to_owned());
            }
        }
        if data.is_empty() {
            if let Output::Project(items) = sink {
                items.push((extra, Value::Null));
                return Ok(vec![]);
            }
            let mut out = raw.to_vec();
            out.extend(b"\n\n");
            return Ok(out);
        }
        let payload = data.join("\n");
        if payload == "[DONE]" {
            if !self.terminal || !self.held.is_empty() {
                return Err(bad_stream());
            }
            if let Output::Project(items) = sink {
                items.push((vec![], json!("[DONE]")));
                return Ok(vec![]);
            }
            return Ok(b"data: [DONE]\n\n".to_vec());
        }
        let event: Value = serde_json::from_str(&payload).map_err(|_| bad_stream())?;
        if !event.is_object() {
            return Err(bad_stream());
        }
        let events = self.translate(event)?;
        self.queue(events, extra, sink)
    }
    pub fn feed(&mut self, chunk: &[u8], final_chunk: bool) -> Result<Vec<u8>> {
        self.feed_to(chunk, final_chunk, &mut Output::Wire)
    }
    pub(crate) fn project(
        &mut self,
        chunk: &[u8],
        eof: bool,
        p: &mut crate::protocol::stream::Projector,
    ) -> Result<std::result::Result<Vec<u8>, crate::protocol::stream::ProtocolFailure>> {
        let mut sink = Output::Project(Vec::new());
        self.feed_to(chunk, eof, &mut sink)?;
        let Output::Project(events) = sink else {
            unreachable!()
        };
        // Retain the projector's normalized batch ceiling without rebuilding an SSE byte stream.
        let mut remaining = p.frame_limit();
        for (lines, value) in &events {
            let metadata: usize = lines.iter().map(|line| line.len() + 1).sum();
            let size = metadata
                + if value.is_null() {
                    1
                } else if value == "[DONE]" {
                    14
                } else {
                    8 + value["type"].as_str().map_or(0, |t| t.len() + 8)
                        + crate::protocol::sse::json_len(value)
                };
            let Some(next) = remaining.checked_sub(size) else {
                return Ok(Err(crate::protocol::stream::ProtocolFailure(
                    "backend event exceeded buffer limit",
                )));
            };
            remaining = next;
        }
        Ok((|| {
            let mut bytes = Vec::new();
            for (lines, value) in events {
                let metadata = lines
                    .iter()
                    .map(String::as_str)
                    .filter(|s| {
                        s.starts_with(':')
                            || s.starts_with("id:")
                            || s.starts_with("retry:")
                            || matches!(*s, "id" | "retry")
                    })
                    .collect();
                let kind = value["type"].as_str().unwrap_or_default().trim().to_owned();
                bytes.extend(p.project_value(
                    &kind,
                    (!value.is_null()).then_some(value),
                    metadata,
                )?);
            }
            if eof {
                bytes.extend(p.feed(&[], true)?);
            }
            Ok(bytes)
        })())
    }
    fn feed_to(&mut self, chunk: &[u8], final_chunk: bool, sink: &mut Output) -> Result<Vec<u8>> {
        if self.closed {
            return Err(bad_stream());
        }
        let mut pending = std::mem::take(&mut self.pending);
        let result = pending.feed(chunk, Framing::Tools, MAX_EVENT, bad_stream, |frame| {
            self.frame(frame, sink)
        });
        self.pending = pending;
        let out = result?;
        if final_chunk {
            self.closed = true;
            if !self.pending.is_blank() || !self.terminal || !self.held.is_empty() {
                return Err(bad_stream());
            }
            self.pending = Frames::default();
        }
        Ok(out)
    }
}
