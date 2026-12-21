use super::*;

impl StreamState {
    fn reserve(&mut self, bytes: usize) -> Result<()> {
        let buffered =
            self.projector.buffered() + self.tools.as_ref().map_or(0, ToolStream::buffered);
        self.reservation
            .resize((buffered + bytes).saturating_mul(8).saturating_add(65536))
    }
    fn project(&mut self, obs: &mut Observation, chunk: &Bytes, eof: bool) -> Result<Vec<u8>> {
        if let Some((_, record)) = &mut obs.failure {
            record.upstream_body(chunk, false);
        }
        if obs.first_ms.upstream_byte.is_none() && !chunk.is_empty() {
            let elapsed = obs.start.elapsed();
            obs.first_ms.upstream_byte = Some(elapsed.as_millis() as u64);
            obs.stats.observe(4, elapsed);
        }
        self.reserve(chunk.len())?;
        let result = if let Some(tools) = &mut self.tools {
            tools.project(chunk, eof, &mut self.projector)?
        } else {
            self.projector.feed(chunk, eof)
        };
        obs.first_ms.observe(
            self.projector.signals,
            obs.start.elapsed().as_millis() as u64,
        );
        let mut measured = self.projector.accounting.clone();
        measured.up_id = measured.up_id.or_else(|| obs.usage.up_id.take());
        obs.usage = measured;
        if let Some(error) = self.projector.history_error.take() {
            return Err(error);
        }
        let data = result.map_err(|error| {
            obs.diagnostic.reason = Some(json!({"code":"stream_protocol_error","message":error.0}));
            ApiError::backend()
        })?;
        self.reserve(data.len())?;
        Ok(data)
    }
}
impl Observation {
    fn output(&mut self, data: Bytes) -> Bytes {
        self.outbytes += data.len();
        self.stats
            .output_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        if let Some((_, record)) = &mut self.failure {
            record.response_body(&data);
        }
        data
    }
}
pub(super) fn stream_response(
    mut response: Response,
    mut state: StreamState,
    mut obs: Observation,
) -> Response {
    obs.diagnostic.stage = "stream";
    if let Some(tx) = &mut obs.tls_request {
        tx.streaming();
    }
    let http_status = response.status().as_u16();
    obs.http_status = Some(http_status);
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Some((_, record)) = &mut obs.failure {
        record.response_headers(response.headers());
        record.response_body(&Bytes::new());
        record.upstream_body(&Bytes::new(), false);
    }
    let stream = async_stream::stream! {
        obs.stage("stream");
        let mut content = false;
        let failure = loop {
            let chunk = match next_chunk(&mut state.upstream, &obs.id, state.deadline, state.idle).await {
                Ok(v) => v,
                Err(e) => break Some(e),
            };
            let eof = chunk.is_none();
            let data = match state.project(&mut obs, &chunk.unwrap_or_default(), eof) {
                Ok(v) => v,
                Err(e) => break Some(e),
            };
            if state.projector.failed {
                obs.diagnostic.reason = state.projector.failure_reason.take();
                obs.status = 502;
                obs.stage("upstream_sse_error");
                obs.failure_error(&ApiError::backend());
                obs.complete = true;
            }
            if !data.is_empty() {
                if !content && state.projector.has_content {
                    content = true;
                    obs.stats.observe(5, obs.start.elapsed());
                }
                yield Ok::<Bytes, std::io::Error>(obs.output(data.into()));
            }
            // A validated terminal ends the protocol. Stateful completion stays
            // buffered until persistence succeeds. Never append a second terminal.
            if state.projector.terminal || eof {
                if !state.projector.failed && let Some(history) = &mut state.projector.history {
                    match wait(state.deadline, history.finish()).await {
                        Ok(tail) if !tail.is_empty() => yield Ok(obs.output(tail.into())),
                        Ok(_) => (),
                        Err(e) => break Some(e),
                    }
                }
                break None;
            }
            tokio::task::yield_now().await;
        };
        if let Some(error) = failure {
            if obs.diagnostic.reason.is_none() { obs.diagnostic.local(&error); }
            obs.status = error.status;
            obs.failure_error(&error);
            obs.complete = true;
            let api = state.projector.api;
            let code = obs.diagnostic.reason.as_ref().and_then(|r| r["code"].as_str()).unwrap_or(&error.code);
            let event = errors::stream_failure(api, code);
            let name = if api == Api::Chat { "" } else { "error" };
            yield Ok(obs.output(crate::protocol::stream::encode_event(name, &event).into()));
        } else if !state.projector.failed {
            obs.status = http_status;
        }
        obs.complete = true;
        drop(obs);
    };
    *response.body_mut() = Body::from_stream(stream);
    response
}

#[test]
fn split_events_separate_first_reasoning_text_and_tool() {
    let mut projector = Projector::new(Api::Chat, true, false, true);
    let mut times = FirstTimes::default();
    for (ms, delta) in [
        (1, json!({"content":""})),
        (8, json!({"reasoning_content":"plan"})),
        (22, json!({"tool_calls":[{"index":0}]})),
        (90, json!({"content":"text"})),
        (110, json!({"content":"more"})),
    ] {
        let wire = crate::protocol::stream::encode_event(
            "",
            &json!({"choices":[{"index":0,"delta":delta}]}),
        );
        for bytes in wire.chunks(3) {
            projector.feed(bytes, false).unwrap();
            times.observe(projector.signals, ms);
        }
    }
    assert_eq!(
        (times.event, times.reasoning, times.tool, times.text),
        (Some(1), Some(8), Some(22), Some(90))
    );
}
