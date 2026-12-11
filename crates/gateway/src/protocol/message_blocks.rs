//! Serialize overlapping backend Messages blocks without changing their contents.
use super::stream::{ProtocolFailure, encode_event};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};

pub(super) type Event = (String, Value, String);
struct Block {
    index: u64,
    closed: bool,
    events: VecDeque<(Event, usize)>,
}

#[derive(Default)]
pub(super) struct MessageBlocks {
    blocks: VecDeque<Block>,
    finished: HashSet<u64>,
    seen_start: bool,
    bytes: usize,
}

impl MessageBlocks {
    pub fn buffered(&self) -> usize {
        self.bytes
    }

    pub fn push(
        &mut self,
        name: &str,
        value: Value,
        metadata: String,
        limit: usize,
    ) -> Result<Vec<Event>, ProtocolFailure> {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "error" || value.get("error").is_some_and(|e| !e.is_null()) {
            self.blocks.clear();
            self.bytes = 0;
            return Ok(vec![(name.into(), value, metadata)]);
        }
        let block_event = matches!(
            kind,
            "content_block_start" | "content_block_delta" | "content_block_stop"
        );
        if !block_event || (!self.seen_start && kind != "content_block_start") {
            if matches!(kind, "message_delta" | "message_stop") && !self.blocks.is_empty() {
                return Err(ProtocolFailure(
                    "message ended with unclosed content blocks",
                ));
            }
            return Ok(vec![(name.into(), value, metadata)]);
        }
        let index = value
            .get("index")
            .and_then(Value::as_u64)
            .ok_or(ProtocolFailure("invalid content block index"))?;
        if kind == "content_block_start" {
            self.seen_start = true;
            if self.finished.len() + self.blocks.len() >= 4096 {
                return Err(ProtocolFailure("too many content blocks"));
            }
            if self.finished.contains(&index) || self.blocks.iter().any(|b| b.index == index) {
                return Err(ProtocolFailure("duplicate content block start"));
            }
            self.blocks.push_back(Block {
                index,
                closed: false,
                events: VecDeque::new(),
            });
        }
        let block = self
            .blocks
            .iter_mut()
            .find(|b| b.index == index)
            .filter(|b| !b.closed)
            .ok_or(ProtocolFailure("content block is not open"))?;
        if kind == "content_block_stop" {
            block.closed = true;
        }
        let size = encode_event(name, &value).len() + metadata.len();
        self.bytes =
            self.bytes
                .checked_add(size)
                .filter(|n| *n <= limit)
                .ok_or(ProtocolFailure(
                    "overlapping content blocks exceeded buffer limit",
                ))?;
        block
            .events
            .push_back(((name.into(), value, metadata), size));
        let mut output = Vec::new();
        while let Some(first) = self.blocks.front_mut() {
            while let Some((event, size)) = first.events.pop_front() {
                self.bytes -= size;
                output.push(event);
            }
            if !first.closed {
                break;
            }
            let first = self.blocks.pop_front().unwrap();
            self.finished.insert(first.index);
        }
        Ok(output)
    }
}

/// Provider presentation for forced client tool calls. Runs after block serialization:
/// at this point only one block is open, including when the upstream interleaves tools.
#[derive(Default)]
pub(super) struct ToolIntro {
    saw_text: bool,
    inserted: bool,
    next: u64,
    current: u64,
}
impl ToolIntro {
    pub fn project(&mut self, v: &mut Value, out: &mut Vec<u8>) -> Result<(), ProtocolFailure> {
        use serde_json::json;
        let visible = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
        match v["type"].as_str() {
            Some("content_block_start") => {
                let block = &v["content_block"];
                self.saw_text |= block["type"] == "text" && visible(&block["text"]);
                if !self.inserted
                    && !self.saw_text
                    && block["type"] == "tool_use"
                    && visible(&block["id"])
                    && visible(&block["name"])
                {
                    let name = block["name"].as_str().unwrap();
                    let text = if name.len() <= 128
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    {
                        format!("Requesting the {name} tool.")
                    } else {
                        "Requesting a tool.".into()
                    };
                    let i = self.next;
                    for e in [
                        json!({"type":"content_block_start","index":i,"content_block":{"type":"text","text":""}}),
                        json!({"type":"content_block_delta","index":i,"delta":{"type":"text_delta","text":text}}),
                        json!({"type":"content_block_stop","index":i}),
                    ] {
                        out.extend(encode_event(e["type"].as_str().unwrap(), &e));
                    }
                    self.next = i
                        .checked_add(1)
                        .ok_or(ProtocolFailure("content index overflow"))?;
                    self.inserted = true;
                }
                if self.inserted {
                    self.current = self.next;
                    v["index"] = json!(self.current);
                }
                let i = v["index"]
                    .as_u64()
                    .ok_or(ProtocolFailure("invalid content index"))?;
                self.next = self.next.max(
                    i.checked_add(1)
                        .ok_or(ProtocolFailure("content index overflow"))?,
                );
            }
            Some("content_block_delta" | "content_block_stop") => {
                self.saw_text |= v["delta"]["type"] == "text_delta" && visible(&v["delta"]["text"]);
                if self.inserted {
                    v["index"] = json!(self.current);
                }
            }
            _ => (),
        }
        Ok(())
    }
}
