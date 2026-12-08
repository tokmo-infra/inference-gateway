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
