use super::*;
pub struct Events {
    pub turn: Turn,
    pending: Vec<u8>,
    scan: usize,
    after: Vec<u8>,
    completed: Option<Value>,
    failed: bool,
}
impl Events {
    pub fn new(turn: Turn) -> Self {
        Self {
            turn,
            pending: Vec::new(),
            scan: 0,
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
        let text = std::str::from_utf8(frame).map_err(|_| unavailable())?;
        let data = text
            .lines()
            .filter_map(|s| s.strip_prefix("data:").map(|s| s.trim_start_matches(' ')))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = frame.to_vec();
        if !data.is_empty() && data != "[DONE]" {
            let mut event: Value = serde_json::from_str(&data).map_err(|_| unavailable())?;
            if let Some(response) = event.get_mut("response").filter(|v| v.is_object()) {
                self.turn.project(response)?;
            }
            if event.get("response_id").is_some() {
                event["response_id"] = json!(self.turn.id);
            }
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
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
        self.pending.extend(chunk);
        let mut consumed = 0;
        let mut out = Vec::new();
        while self.scan + 1 < self.pending.len() {
            let rest = &self.pending[self.scan..];
            let sep = if rest.starts_with(b"\r\n\r\n") {
                4
            } else if rest.starts_with(b"\n\n") {
                2
            } else if rest.starts_with(b"\n\r\n") {
                3
            } else {
                0
            };
            if sep == 0 {
                if rest.len() < 4 && matches!(rest[0], b'\r' | b'\n') {
                    break;
                }
                self.scan += 1;
                continue;
            }
            if self.scan - consumed > MAX_HISTORY + 8192 {
                return Err(unavailable());
            }
            let frame = self.pending[consumed..self.scan].to_vec();
            out.extend(self.frame(&frame)?);
            self.scan += sep;
            consumed = self.scan;
        }
        if consumed > 0 {
            self.pending.drain(..consumed);
            self.scan -= consumed;
        }
        if self.pending.len() > MAX_HISTORY + 8192 {
            return Err(unavailable());
        }
        Ok(out)
    }
    pub async fn finish(&mut self) -> Result<Vec<u8>> {
        if self.pending.iter().any(|b| !b.is_ascii_whitespace())
            || self.completed.is_none() && !self.failed
        {
            return Err(unavailable());
        }
        if let Some(response) = &self.completed {
            self.turn.persist(response).await?;
        }
        Ok(std::mem::take(&mut self.after))
    }
}
