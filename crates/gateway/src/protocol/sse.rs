//! Incremental SSE framing. Payload parsing and terminal rules belong to each consumer.
pub(crate) fn json_len(v: &serde_json::Value) -> usize {
    let mut count = crate::transport::budget::JsonSize(0);
    serde_json::to_writer(&mut count, v).expect("JSON value");
    count.0
}

#[derive(Default)]
pub(crate) struct Frames {
    bytes: Vec<u8>,
    scan: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Framing {
    Normalized,
    History,
    Tools,
}

impl Frames {
    pub fn len(&self) -> usize {
        self.bytes.len()
    }
    pub fn is_blank(&self) -> bool {
        self.bytes.iter().all(u8::is_ascii_whitespace)
    }

    pub fn feed<E>(
        &mut self,
        chunk: &[u8],
        mode: Framing,
        limit: usize,
        too_large: impl Fn() -> E,
        mut emit: impl FnMut(&[u8]) -> Result<Vec<u8>, E>,
    ) -> Result<Vec<u8>, E> {
        use Framing::*;
        // Projector normalizes line endings and limits the whole batch. Raw consumers
        // preserve metadata verbatim and enforce the limit on each event instead.
        if matches!(mode, Normalized) {
            for &byte in chunk {
                if byte == b'\n' && self.bytes.last() == Some(&b'\r') {
                    self.bytes.pop();
                    self.scan = self.scan.min(self.len().saturating_sub(1));
                }
                self.bytes.push(byte);
            }
            if self.len() > limit {
                return Err(too_large());
            }
        } else {
            self.bytes.extend_from_slice(chunk);
        }
        let mut out = Vec::new();
        let mut start = 0;
        while self.scan + 1 < self.len() {
            let rest = &self.bytes[self.scan..];
            let width = match (mode, rest) {
                (_, [b'\n', b'\n', ..]) => 2,
                (Tools | History, [b'\r', b'\n', b'\r', b'\n', ..]) => 4,
                (Tools | History, [b'\n', b'\r', b'\n', ..]) => 3,
                (Tools, [b'\r', b'\n', b'\n', ..]) => 3,
                (Tools | History, [b'\r' | b'\n', ..]) if rest.len() < 4 => break,
                _ => {
                    self.scan += 1;
                    continue;
                }
            };
            let event = &self.bytes[start..self.scan];
            if event.len() > limit {
                return Err(too_large());
            }
            if !event.is_empty() || !matches!(mode, Tools) {
                out.extend(emit(event)?);
            }
            self.scan += width;
            start = self.scan;
        }
        self.bytes.drain(..start);
        self.scan -= start;
        if self.len() > limit {
            return Err(too_large());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_every_split_including_split_crlf_and_utf8() {
        let wire = "id: 1\r\ndata: 文字\r\n\r\ndata: 2\n\r\ndata: 3\n\n".as_bytes();
        for mode in [Framing::Normalized, Framing::History, Framing::Tools] {
            for split in 0..=wire.len() {
                let mut frames = Frames::default();
                let mut events = Vec::new();
                for chunk in [&wire[..split], &wire[split..]] {
                    frames
                        .feed(
                            chunk,
                            mode,
                            128,
                            || "too large",
                            |frame| {
                                events.push(std::str::from_utf8(frame).unwrap().to_owned());
                                Ok(vec![])
                            },
                        )
                        .unwrap();
                }
                let first = if matches!(mode, Framing::Normalized) {
                    "id: 1\ndata: 文字"
                } else {
                    "id: 1\r\ndata: 文字"
                };
                assert_eq!(events, [first, "data: 2", "data: 3"]);
                assert_eq!(frames.len(), 0);
            }
        }
    }

    #[test]
    fn normalized_limits_batch_but_raw_limits_each_frame_and_partial_tail() {
        let mut batch = Frames::default();
        let emit = |frame: &[u8]| Ok(frame.to_vec());
        let wire = b"abc\n\nxyz\n\n";
        assert!(
            batch
                .feed(wire, Framing::Normalized, 3, || (), emit)
                .is_err()
        );
        for mode in [Framing::Tools, Framing::History] {
            let mut frames = Frames::default();
            assert_eq!(frames.feed(wire, mode, 3, || (), emit).unwrap(), b"abcxyz");
            assert!(frames.feed(b"abcd", mode, 3, || (), emit).is_err());
        }
    }
}
