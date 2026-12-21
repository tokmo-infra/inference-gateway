use super::*;
use crate::protocol::sse::{Frames, Framing};
pub struct Events {
    pub turn: Turn,
    pending: Frames,
    after: Vec<u8>,
    completed: Option<Value>,
    failed: bool,
}
impl Events {
    pub fn new(turn: Turn) -> Self {
        Self {
            turn,
            pending: Frames::default(),
            after: Vec::new(),
            completed: None,
            failed: false,
        }
    }
    pub fn buffered(&self) -> usize {
        self.pending.len()
            + self.after.len()
            + self.completed.as_ref().map_or(0, |v| encode(v).len())
    }
    fn frame(&mut self, frame: &[u8]) -> Result<Vec<u8>> {
        let text = std::str::from_utf8(frame).or_unavailable()?;
        let data = text
            .lines()
            .filter_map(|s| s.strip_prefix("data:").map(|s| s.trim_start_matches(' ')))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = frame.to_vec();
        if !data.is_empty() && data != "[DONE]" {
            let mut event: Value = serde_json::from_str(&data).or_unavailable()?;
            self.project_event(&mut event)?;
            let extra = text
                .lines()
                .filter(|s| !s.starts_with("data:"))
                .collect::<Vec<_>>()
                .join("\n");
            out = extra.into_bytes();
            if !out.is_empty() {
                out.push(b'\n')
            }
            out.extend(b"data: ");
            out.extend(encode(&event));
        }
        out.extend(b"\n\n");
        self.emit(out)
    }
    // The live projector hands us a parsed event. feed() remains available to
    // consumers which receive already serialized SSE (including replay).
    pub(crate) fn project_event(&mut self, event: &mut Value) -> Result<()> {
        if let Some(response) = event.get_mut("response").filter(|v| v.is_object()) {
            self.turn.project(response)?;
        }
        if event.get("response_id").is_some() {
            event["response_id"] = json!(self.turn.id);
        }
        let kind = event["type"].as_str().unwrap_or("");
        if matches!(kind, "response.completed" | "response.incomplete") {
            if self.completed.is_some()
                || self.failed
                || event["response"]["status"] != kind.trim_start_matches("response.")
            {
                return Err(unavailable());
            }
            self.completed = Some(event["response"].clone());
        } else if matches!(kind, "error" | "response.failed") {
            if self.completed.is_some() {
                return Err(unavailable());
            }
            self.failed = true;
        }
        Ok(())
    }
    pub(crate) fn emit(&mut self, out: Vec<u8>) -> Result<Vec<u8>> {
        if out.len() > MAX_HISTORY + 8192 {
            return Err(unavailable());
        }
        if self.completed.is_some() {
            if self.after.len() + out.len() > MAX_HISTORY + 8192 {
                return Err(unavailable());
            }
            self.after.extend(out);
            Ok(vec![])
        } else {
            Ok(out)
        }
    }
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<u8>> {
        let mut pending = std::mem::take(&mut self.pending);
        let result = pending.feed(
            chunk,
            Framing::History,
            MAX_HISTORY + 8192,
            unavailable,
            |frame| self.frame(frame),
        );
        self.pending = pending;
        result
    }
    pub async fn finish(&mut self) -> Result<Vec<u8>> {
        if !self.pending.is_blank() || self.completed.is_none() && !self.failed {
            return Err(unavailable());
        }
        if let Some(response) = &self.completed {
            self.turn.persist(response).await?;
        }
        Ok(std::mem::take(&mut self.after))
    }
}
