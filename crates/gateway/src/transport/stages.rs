//! An ingress request pins a single Rules snapshot through dispatch and projection.
use super::*;
use crate::config::Binding;
use crate::error::invalid;
use http::request::Parts;

pub(super) struct ParsedRequest {
    pub parts: Parts,
    pub body: Value,
    pub reservation: Reservation,
}
pub(super) async fn parse_request(
    app: &App,
    request: Request,
    rules: &Rules,
    obs: &mut Observation,
) -> Result<ParsedRequest> {
    let (parts, body) = request.into_parts();
    let mut reservation = app.body_budget.reservation();
    obs.diagnostic.stage = "request_read";
    obs.stage("read_request");
    let caller = obs.caller.clone();
    let canary = parts.extensions.get::<maintenance_canary::Canary>();
    let cap = caller
        .as_ref()
        .map_or(256 * 1024 * 1024, ingress::VerifiedCaller::body_limit)
        .min(rules.media_limits.map_or(usize::MAX, |l| l.body_mib << 20))
        .min(if canary.is_some() {
            maintenance_canary::BODY_CAP
        } else {
            usize::MAX
        });
    if let Some(n) = content_length(&parts.headers) {
        if n > cap as u64 {
            return Err(body_too_large());
        }
        if let Some(tx) = &mut obs.tls_request {
            tx.read_bytes(n as usize)?;
        }
    }
    let listener_upload_seconds = caller
        .as_ref()
        .map_or(900, ingress::VerifiedCaller::upload_seconds);
    #[cfg(feature = "wan-zstd")]
    let frame = wan_zstd::classify(&parts.headers, &obs.source, caller.as_ref(), cap)?;
    let mut read = Vec::new();
    let received = wait(
        Some(obs.start + Duration::from_secs(listener_upload_seconds)),
        read_request(
            body,
            &mut reservation,
            cap,
            &mut read,
            obs.tls_request.as_mut(),
        ),
    )
    .await;
    let upload_time = obs.start.elapsed();
    let raw = Bytes::from(read);
    #[cfg(feature = "wan-zstd")]
    let (raw, reservation) = if let Some(frame) = frame {
        // Never send partial compressed data to the JSON diagnostics pipeline.
        if let Err(error) = &received {
            return Err(error.clone());
        }
        let start = Instant::now();
        let len = frame.expanded_bytes(&raw, cap)?;
        if let Some(tx) = &mut obs.tls_request {
            tx.read_bytes(len)?;
        }
        frame.reserve(&mut reservation, len).await?;
        let decoded = cpu(app, move || frame.unpack(raw, reservation, len)).await?;
        wan_zstd::observe_decode(start.elapsed());
        decoded
    } else {
        (raw, reservation)
    };
    obs.inbytes = raw.len();
    if let Some((_, record)) = &mut obs.failure
        && (received.is_ok() || !raw.is_empty())
    {
        record.request_body(&raw, received.is_err());
    }
    received?;
    app.metrics
        .input_bytes
        .fetch_add(raw.len() as u64, Ordering::Relaxed);
    app.metrics.observe(0, upload_time);
    obs.diagnostic.stage = "json_parse";
    obs.stage("validate_request");
    let (body, reservation) = cpu(app, move || {
        let body = super::deep_tools::parse(&raw)?;
        Ok((body, reservation))
    })
    .await?;
    obs.diagnostic.stage = "request_validation";
    if !body.is_object() {
        return invalid("", "Request body must be an object.");
    }
    // Capture before any compatibility rewrite. Never log arbitrary field values.
    obs.stream_input = match body.get("stream") {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(true)) => "true",
        Some(Value::Bool(false)) => "false",
        Some(_) => "invalid",
    };
    obs.stream = body["stream"] == true;
    Ok(ParsedRequest {
        parts,
        body,
        reservation,
    })
}
pub(super) struct Deadlines {
    pub prepare: Option<Instant>,
    end: Option<Instant>,
    idle: Option<Duration>,
}
impl Deadlines {
    pub(super) fn new(
        binding: &Binding,
        family: Family,
        managed_conversation: bool,
        stream: bool,
        start: Instant,
    ) -> Self {
        let mut deadline = binding
            .timeout_seconds
            .map(|t| start + Duration::from_secs_f64(t));
        if managed_conversation {
            let limits = history::limits();
            let seconds = if stream {
                limits.stream
            } else {
                limits.nonstream
            };
            let limit = start + Duration::from_secs(seconds);
            deadline = Some(deadline.map_or(limit, |d| d.min(limit)));
        }
        let idle = (family == Family::Kimi).then(|| Duration::from_secs(900));
        let mut preparation_deadline = match (deadline, idle) {
            (Some(d), Some(idle)) => Some(d.min(start + idle)),
            (None, Some(idle)) => Some(start + idle),
            (d, _) => d,
        };
        if managed_conversation {
            let limit = start + Duration::from_secs(history::limits().prepare);
            preparation_deadline = Some(preparation_deadline.map_or(limit, |d| d.min(limit)));
        }
        Self {
            prepare: preparation_deadline,
            end: deadline,
            idle,
        }
    }
}
// All phases borrow the same authorized route and immutable binding snapshot.
#[derive(Clone, Copy)]
pub(super) struct RequestRoute<'a> {
    pub app: &'a Arc<App>,
    pub model: &'a str,
    pub binding: &'a Binding,
    pub caller: Option<&'a ingress::VerifiedCaller>,
    pub parts: &'a Parts,
    pub api: Api,
    pub managed_conversation: bool,
    pub anonymous_response: bool,
    pub public_tls: bool,
    pub family: Family,
    pub grant: &'a str,
    pub wg_channel: Option<&'a ingress::HistoryChannel>,
}
impl RequestRoute<'_> {
    pub(super) async fn prepare_history(
        self,
        body: &mut Value,
        bound: &mut backends::Bound,
        conversation_retry: Option<String>,
    ) -> Result<Option<Turn>> {
        let Self {
            app,
            model,
            binding,
            caller,
            parts,
            ..
        } = self;
        if !self.managed_conversation && (self.api != Api::Responses || self.anonymous_response) {
            return Ok(None);
        }
        let enabled = || {
            app.history_models.contains("*") || app.history_models.contains(&model.to_lowercase())
        };
        if self.managed_conversation {
            let caller = caller.ok_or_else(history::unavailable)?;
            let cluster = app
                .history
                .as_ref()
                .filter(|c| c.supports_conversations() && enabled())
                .ok_or_else(history::unavailable)?;
            let owner = conversations::owner(app, caller, cluster)?;
            let scope = cluster.contract_scope(&bound.scope);
            bound.headers.remove("idempotency-key");
            return Turn::prepare_managed(
                cluster.clone(),
                body,
                model,
                &owner,
                &scope,
                Some(app.body_budget.reservation()),
                conversation_retry,
            )
            .await;
        }
        let owner = binding.history_owner(model);
        let previous = &body["previous_response_id"];
        if owner != "shim" {
            // A native backend may share history. Never delegate public history lookup.
            if caller.is_some() && owner == "backend" {
                if !previous.is_null()
                    || !body["conversation"].is_null()
                    || !body["previous_input_messages"].is_null()
                {
                    return Err(history::missing());
                }
                body["store"] = json!(false);
            } else if previous
                .as_str()
                .is_some_and(|id| id.starts_with("resp_shim_"))
            {
                return Err(history::missing());
            }
            return Ok(None);
        }
        for key in ["conversation", "previous_input_messages"] {
            if !body[key].is_null() {
                return invalid(
                    key,
                    "This history parameter is not supported by the selected binding.",
                );
            }
        }
        // The rollout list gates new roots only. Turn::prepare checks owner, model and scope.
        let prior = previous.as_str().and_then(history::parse_id);
        let required = body["store"] != false || !previous.is_null();
        let turn = if let Some(cluster) = app
            .history
            .as_ref()
            .filter(|_| prior.is_some() || enabled())
        {
            let scope = if let Some(channel) = self.wg_channel {
                if previous.is_string() && prior.is_none_or(|(owner, _)| owner != cluster.node) {
                    return Err(history::missing());
                }
                cluster.contract_scope(&self.partition(channel))
            } else if binding.history_require_identity && caller.is_none() && required {
                cluster.signed_contract_scope(&bound.scope, &parts.headers)?
            } else {
                cluster.contract_scope(&bound.scope)
            };
            Turn::prepare(cluster.clone(), body, model, &parts.headers, Some(&scope)).await?
        } else if required {
            return Err(history::unavailable());
        } else {
            None
        };
        let object = body.as_object_mut().unwrap();
        object.remove("previous_response_id");
        object.remove("previous_input_messages");
        Ok(turn)
    }

    fn partition(&self, channel: &ingress::HistoryChannel) -> String {
        let Self {
            app,
            model,
            binding,
            ..
        } = *self;
        let mut parts = vec![app.tenant.as_str()];
        let purpose = match channel {
            ingress::HistoryChannel::PythonCredential(digest) => {
                parts.push(digest);
                "wg-python-credential-history/v1"
            }
            ingress::HistoryChannel::PythonPeer(peer) => {
                parts.push(peer);
                "wg-python-peer-history/v1"
            }
            ingress::HistoryChannel::Local(label) => {
                // Preserve the original row-local partition byte for byte.
                parts.extend([self.caller.unwrap().name(), label.as_str()]);
                "wg-local-history/v1"
            }
            ingress::HistoryChannel::Shared(label) => {
                parts.push(label);
                "wg-shared-history/v1"
            }
        };
        parts.extend([
            model,
            &binding.namespace,
            &binding.profile,
            &binding.version,
            binding.id.as_deref().unwrap_or(model),
        ]);
        backends::opaque_id(&app.key, purpose, &parts)
    }
}
pub(super) struct Dispatch<'a> {
    pub up: &'a str,
    pub path: &'a str,
    pub beta_chat: bool,
    pub has_media: bool,
    pub media_api: Option<(crate::protocol::Api, crate::config::prefill::MediaPolicy)>,
    pub check_origin: bool,
    pub preparation_deadline: Option<Instant>,
}
impl Dispatch<'_> {
    pub(super) async fn send(
        self,
        app: &Arc<App>,
        obs: &mut Observation,
        body: Value,
        reservation: Reservation,
        turn: Option<&Turn>,
        mut headers: http::HeaderMap,
    ) -> Result<reqwest::Response> {
        let Self {
            up,
            path,
            beta_chat,
            has_media,
            media_api,
            check_origin,
            preparation_deadline,
        } = self;
        let replay_guard = turn.and_then(Turn::serialization_guard);
        let (payload, media) = cpu(app, move || {
            let _replay_guard = replay_guard;
            let media = media_api.map(|(api, kind)| {
                kind.measure(&body, api)
            });
            let payload = budget::serialize_request(body, reservation)?;
            Ok((payload, media))
        })
        .await?;
        if let Some(media) = media {
            let name = crate::config::prefill::HEADER;
            let base = headers.get(name).ok_or_else(ApiError::backend)?;
            if let Some(value) = media.header(base, payload.len()) {
                headers.insert(name, value);
            } else {
                headers.remove(name);
            }
        }
        app.metrics.observe(2, obs.start.elapsed());
        let sent = Instant::now();
        let upstream = up.trim_end_matches('/');
        let url = if beta_chat {
            // Keep the listener's existing query policy: verified channels strip
            // it, and direct LAN requests only keep it after query validation.
            let suffix = path
                .strip_prefix(DEEPSEEK_BETA_CHAT)
                .ok_or_else(ApiError::backend)?;
            format!("{upstream}/v1/chat/completions{suffix}")
        } else {
            format!("{upstream}{path}")
        };
        let length = payload.len();
        if let Some(tx) = &mut obs.tls_request {
            tx.prepared_bytes(length);
        }
        let payload = if let Some(bandwidth) = app.bandwidth.clone().filter(|_| has_media) {
            let stream = async_stream::stream! {for offset in (0..payload.len()).step_by(16384){let end=(offset+16384).min(payload.len());bandwidth.take(end-offset).await;yield Ok::<Bytes,std::io::Error>(payload.slice(offset..end));}};
            reqwest::Body::wrap_stream(stream)
        } else {
            reqwest::Body::from(payload)
        };
        obs.diagnostic.stage = "upstream_send";
        obs.stage("upstream_send");
        if let Some(tx) = &mut obs.tls_request {
            tx.upstream();
        }
        let upstream = wait(preparation_deadline, async {
            if check_origin {
                // Consult the request's snapshot even if a reload has removed this origin.
                app.verify_selected_origin(up).await.map_err(|error| {
                    eprintln!("hot backend dispatch refused: {error}");
                    ApiError::backend()
                })?;
            }
            app.client
                .post(url)
                .headers(headers)
                .header("content-type", "application/json")
                .header("content-length", length)
                .body(payload)
                .send()
                .await
                .map_err(|e| transport(e, &obs.id, "upstream_send"))
        })
        .await?;
        app.metrics.observe(3, sent.elapsed());
        Ok(upstream)
    }
}
pub(super) struct ResponsePlan<'a> {
    pub route: RequestRoute<'a>,
    pub include: bool,
    pub forced_tool_intro: bool,
    pub kimi_summary: bool,
    pub legacy_functions: bool,
    pub restore: Option<tools::ToolAdapter>,
    pub turn: Option<Turn>,
    pub reasoning_session: Option<reasoning_tokens::Session>,
    pub response_echo: Option<crate::protocol::responses::ResponseEcho>,
    pub check: Option<moderation::Check<'a>>,
    pub client_fields: errors::ClientFields,
    pub deadlines: Deadlines,
}
impl ResponsePlan<'_> {
    pub(super) async fn project(
        mut self,
        obs: &mut Observation,
        mut upstream: reqwest::Response,
        up: &str,
        labels: Vec<String>,
    ) -> Result<(Response, Option<StreamState>)> {
        let RequestRoute {
            app,
            api,
            model,
            binding,
            family,
            ..
        } = self.route;
        let Deadlines {
            end: deadline,
            idle,
            ..
        } = self.deadlines;
        let status = upstream.status();
        if let Some(tx) = &mut obs.tls_request {
            tx.response_status(status.as_u16());
        }
        obs.diagnostic
            .upstream_headers(status.as_u16(), upstream.headers());
        obs.usage.up_id = upstream
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| {
                s.len() <= 256
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            })
            .map(str::to_owned);
        obs.stage("upstream_response");
        if let Some((_, record)) = &mut obs.failure {
            record.upstream_headers(upstream.headers());
            record.put("upstream_status", json!(status.as_u16()));
            for name in ["x-request-id", "x-tokmo-request-id"] {
                if let Some(v) = upstream.headers().get(name).and_then(|v| v.to_str().ok()) {
                    record.put("upstream_request_id", json!(clean(v)));
                    break;
                }
            }
        }
        let mut response = Response::builder().status(status);
        let headers = response.headers_mut().unwrap();
        let nominated = crate::protocol::headers::nominated(upstream.headers());
        for (name, value) in upstream.headers() {
            if !crate::protocol::headers::hop_by_hop(name.as_str())
                && !matches!(name.as_str(), "server" | "content-encoding")
                && !nominated.iter().any(|s| s == name.as_str())
                && !(self.route.public_tls
                    && name.as_str().replace('_', "-").starts_with("x-shim-"))
            {
                headers.append(name, value.clone());
            }
        }
        headers.insert("x-request-id", header(&obs.id));
        headers.insert("x-tokmo-request-id", header(&obs.id));
        if !self.route.public_tls {
            headers.insert("x-shim-applied", header(&labels.join(",")));
        }
        headers.insert("server", HeaderValue::from_static("tokmo"));
        if obs.caller.is_none()
            && obs
                .source
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| match ip {
                    std::net::IpAddr::V4(v) => v.is_private() || v.is_loopback(),
                    std::net::IpAddr::V6(v) => v.is_loopback() || v.is_unique_local(),
                })
        {
            headers.insert("x-shim-route", header(up));
        }
        if !status.is_success() {
            if self.route.managed_conversation
                && matches!(status, StatusCode::NOT_FOUND | StatusCode::CONFLICT)
            {
                // Only the authority may report missing conversations or turn conflicts.
                return Err(history::unavailable());
            }
            obs.diagnostic.stage = "upstream_http_error";
            let (raw, clipped) = read_response(
                &mut upstream,
                obs,
                65536,
                deadline.or(Some(Instant::now() + Duration::from_secs(10))),
                idle,
                None,
            )
            .await?;
            let raw = Bytes::from(raw);
            obs.diagnostic.upstream_body(&raw, api);
            let mut error = errors::from_http_with_fields(
                status.as_u16(),
                &raw,
                api,
                clipped,
                &self.client_fields,
            )
            .error;
            if status == 422 && error.status == 400 && api == Api::Messages
                && binding.contract(model).messages_compat
                && backends::prepare::ds41_dynamo_options(model, binding)
            {
                error.status = 422;
            }
            obs.error_code = Some(error.code.clone());
            if let Some((_, record)) = &mut obs.failure {
                record.stage("upstream_http");
                record.error(&error);
                record.upstream_body(&raw, clipped);
            }
            let validation = status == 400 || status == 422 && matches!(error.status, 400 | 422);
            let record = obs.failure.as_mut().map(|(_, r)| r);
            return Ok((render_error(&error, api, &obs.id, record, validation), None));
        }
        let cache_writes = if family == Family::Kimi && api == Api::Chat {
            crate::protocol::cache_usage::CacheWrites::from_headers(upstream.headers())
        } else {
            None
        };
        let content_type = upstream
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let sse = content_type
            .to_ascii_lowercase()
            .starts_with("text/event-stream");
        if self.route.managed_conversation {
            let mime = content_type.split(';').next().unwrap_or("").trim();
            let expected = if obs.stream {
                "text/event-stream"
            } else {
                "application/json"
            };
            if status != StatusCode::OK || !mime.eq_ignore_ascii_case(expected) {
                return Err(ApiError::backend());
            }
        }
        if self.check.is_some() && (sse || status != StatusCode::OK) {
            return Err(ApiError::backend());
        }
        let kimi_stateless = api == Api::Responses
            && family == Family::Kimi
            && binding.history_owner(model) == "stateless";
        let kimi_router_chat =
            api == Api::Chat && family == Family::Kimi && binding.target == Target::Router;
        if sse {
            if api == Api::CountTokens {
                return Err(ApiError::backend());
            }
            let mut reservation = app.stream_budget.reservation();
            reservation.resize(65536)?;
            let mut projector = Projector::new(
                api,
                binding.target != Target::Dynamo,
                family == Family::DeepSeek,
                self.include,
            );
            projector.history = self.turn.map(history::events::Events::new);
            if api == Api::Responses && backends::prepare::ds41_dynamo_options(model, binding) {
                projector.enable_response_failed(model);
            }
            projector.kimi_router_chat = kimi_router_chat;
            if self.forced_tool_intro {
                projector.enable_forced_tool_intro();
            }
            projector.kimi_summary = self.kimi_summary;
            projector.cache_writes = cache_writes;
            if kimi_stateless {
                projector.response_metadata = crate::models::kimi::stateless_response_metadata();
            }
            if self.route.anonymous_response {
                plain_compat::stateless_metadata(&mut projector.response_metadata);
            }
            projector.reasoning_session = self.reasoning_session;
            projector.response_echo = self.response_echo;
            projector.legacy_chat = self
                .legacy_functions
                .then(legacy_chat::LegacyChatStream::default);
            return Ok((
                response
                    .body(Body::empty())
                    .map_err(|_| ApiError::backend())?,
                Some(StreamState {
                    upstream,
                    projector,
                    tools: self.restore.map(ToolStream::new),
                    reservation,
                    deadline,
                    idle,
                }),
            ));
        }
        let mut reservation = app.stream_budget.reservation();
        obs.diagnostic.stage = "upstream_read";
        let (raw, _) = read_response(
            &mut upstream,
            obs,
            (if self.route.managed_conversation {
                16
            } else {
                64
            }) * 1024
                * 1024,
            deadline,
            idle,
            Some(&mut reservation),
        )
        .await?;
        let raw = Bytes::from(raw);
        if let Some((_, record)) = &mut obs.failure {
            record.upstream_body(&raw, false);
        }
        let dynamo = binding.target == Target::Dynamo;
        let shim_history = binding.history_owner(model) == "shim";
        obs.diagnostic.stage = "response_projection";
        let (projected, measured) = cpu(app, move || {
            measure_and_project(&raw, api, |mut value| {
                if dynamo {
                    project_response(&mut value, api, family == Family::DeepSeek)
                        .map_err(|_| ApiError::backend())?;
                } else if kimi_router_chat {
                    crate::protocol::stream::kimi_chat_cache(&mut value);
                }
                if api == Api::Responses {
                    crate::protocol::stream::responses_usage(&mut value);
                }
                if let Some(writes) = cache_writes {
                    writes.project_chat(&mut value);
                }
                if let Some(adapter) = self.restore {
                    adapter.restore_response(&mut value)?;
                }
                if let Some(session) = &mut self.reasoning_session {
                    session.response(&mut value, true)?;
                }
                if self.kimi_summary {
                    crate::protocol::kimi_summary::response(&mut value);
                }
                if let Some(echo) = self.response_echo {
                    echo.project(&mut value);
                }
                if self.legacy_functions {
                    legacy_chat::restore_response(&mut value)?;
                }
                if kimi_stateless {
                    value
                        .as_object_mut()
                        .ok_or_else(ApiError::backend)?
                        .extend(crate::models::kimi::stateless_response_metadata());
                }
                if self.route.anonymous_response {
                    plain_compat::stateless_metadata(
                        value.as_object_mut().ok_or_else(ApiError::backend)?,
                    );
                }
                Ok(value)
            })
        })
        .await?;
        let old_id = obs.usage.up_id.take();
        obs.usage = measured;
        obs.usage.up_id = obs.usage.up_id.take().or(old_id);
        let mut value = projected?;
        if let Some(turn) = self.turn.as_ref() {
            turn.project(&mut value)?;
            if !self.route.managed_conversation {
                wait(deadline, turn.persist(&value)).await?;
            }
        } else if api == Api::Responses && shim_history {
            value["store"] = json!(false);
            value["previous_response_id"] = Value::Null;
        }
        let moderated_sse = self.check.is_some() && obs.stream;
        let data = if let Some(check) = self.check {
            obs.diagnostic.stage = "moderation_output";
            obs.stage("moderation_output");
            let doc = moderation::output(&value)?;
            if wait(deadline, check.blocked(app, &doc)).await? {
                value = moderation::refusal(self.route.grant, Some(value["usage"].take()));
            }
            moderation::encode(&value, obs.stream, self.include)?
        } else if self.route.managed_conversation {
            if !matches!(value["status"].as_str(), Some("completed" | "incomplete")) {
                return Err(ApiError::backend());
            }
            let (data, value) = cpu(app, move || {
                let data = serde_json::to_vec(&value).map_err(|_| ApiError::backend())?;
                if data.len() > 16 * 1024 * 1024 {
                    return Err(ApiError::backend());
                }
                Ok((data, value))
            })
            .await?;
            wait(
                deadline,
                self.turn
                    .as_ref()
                    .ok_or_else(ApiError::backend)?
                    .persist(&value),
            )
            .await?;
            data
        } else {
            cpu(app, move || {
                serde_json::to_vec(&value).map_err(|_| ApiError::backend())
            })
            .await?
        };
        response.headers_mut().unwrap().insert(
            "content-type",
            HeaderValue::from_static(if moderated_sse {
                "text/event-stream"
            } else {
                "application/json"
            }),
        );
        app.metrics
            .output_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        obs.outbytes = data.len();
        // Hold the response reservation until Hyper consumes or drops the payload.
        let data = Bytes::from(data);
        let payload = data.clone();
        let stream = async_stream::stream! {let _reservation=reservation;yield Ok::<Bytes,std::io::Error>(payload);};
        let response = response
            .body(Body::from_stream(stream))
            .map_err(|_| ApiError::backend())?;
        if status != StatusCode::OK {
            capture_response(obs.failure.as_mut().map(|(_, r)| r), &response, &data);
        }
        Ok((response, None))
    }
}

// Measurement belongs to the received response, even when a later adapter fails.
fn measure_and_project(
    raw: &[u8],
    api: Api,
    project: impl FnOnce(Value) -> Result<Value>,
) -> Result<(Result<Value>, ledger::Usage)> {
    let value: Value = serde_json::from_slice(raw).map_err(|_| ApiError::backend())?;
    let mut measured = ledger::Usage::default();
    measured.observe(&value, api);
    let result = if !value.is_object() || crate::protocol::stream::is_error(&value) {
        Err(ApiError::backend())
    } else {
        project(value)
    };
    Ok((result, measured))
}

#[test]
fn measured_usage_survives_projection_failure() {
    let raw = br#"{"id":"res_1","usage":{"input_tokens":88,"output_tokens":3}}"#;
    let (result, usage) = measure_and_project(raw, Api::Responses, |_| {
        Err(ApiError::invalid("tools", "invalid tool"))
    })
    .unwrap();
    assert!(result.is_err());
    assert_eq!(
        (usage.prompt, usage.completion, usage.up_id.as_deref()),
        (Some(88), Some(3), Some("res_1"))
    );
}

pub(super) struct PrivateResponses {
    pub stored_prompt: bool,
    encrypted: bool,
}
impl PrivateResponses {
    pub(super) fn validate(
        route: RequestRoute<'_>,
        rules: &Rules,
        ds41_responses: bool,
        body: &mut Value,
        reservation: &mut Reservation,
    ) -> Result<Self> {
        let RequestRoute {
            app,
            binding,
            parts,
            api,
            caller,
            ..
        } = route;
        // Apply the hot policy after resolving aliases. No channel grant is added:
        // ordinary ingress authorization and inline-only checks still apply.
        if api == Api::Responses
            && binding.responses_encrypted_reasoning == Some(false)
            && (reasoning_tokens::requested(body) || reasoning_tokens::has_input(body))
        {
            return invalid(
                "reasoning.encrypted_content",
                "Encrypted reasoning is disabled on this model.",
            );
        }
        let encrypted_reasoning = api == Api::Responses
            && binding
                .responses_encrypted_reasoning
                .unwrap_or(ds41_responses || app.reasoning_keys.is_some());
        if api == Api::Responses && !encrypted_reasoning && reasoning_tokens::has_shim_input(body) {
            return invalid(
                "input.encrypted_content",
                "This encrypted reasoning token is not valid on the selected binding.",
            );
        }
        let encrypted = encrypted_reasoning
            && (reasoning_tokens::requested(body) || reasoning_tokens::has_input(body));
        let stored_prompt = ds41_responses && !body["prompt"].is_null();
        if ds41_responses {
            rules.responses_prompt_registry.apply(
                body,
                || {
                    use crate::protocol::prompt_registry::{Tenant, TenantKind};
                    if let Some(caller) = caller.as_ref() {
                        // A stored prompt requires a caller registry credential.
                        return (!caller.ephemeral() && caller.auth == "key")
                            .then(|| Tenant(TenantKind::IngressCaller, caller.name()));
                    }
                    app.prompt_edge_identity.as_ref()?.tenant(&parts.headers)
                },
                reservation,
            )?;
        }
        if stored_prompt || encrypted {
            // Private features only accept fully inline, synchronous input on every listener.
            plain_compat::reject_backend_references(&body["input"])?;
            if !body["prompt"].is_null() {
                return invalid(
                    "prompt",
                    "A private Responses request cannot use an upstream stored prompt.",
                );
            }
            if body
                .get("background")
                .is_some_and(|v| !v.is_null() && v != false)
            {
                return invalid(
                    "background",
                    "Private Responses features require a synchronous request.",
                );
            }
            // Issuance and replay both default to stateless before history preparation.
            if body.get("store").is_some_and(|v| v != false) {
                return invalid(
                    "store",
                    "Use store:false and inline input with this feature.",
                );
            }
            if let Some(field) = ["previous_response_id", "conversation", "previous_input_messages"]
                .into_iter()
                .find(|key| !body[*key].is_null())
            {
                return invalid(field, "Omit this field and send the full history in input.");
            }
            body["store"] = json!(false);
        }
        Ok(Self {
            stored_prompt,
            encrypted,
        })
    }
    pub(super) fn session(
        self,
        route: RequestRoute<'_>,
        bound_scope: &str,
        body: &Value,
    ) -> Result<Option<reasoning_tokens::Session>> {
        let RequestRoute {
            app,
            caller,
            public_tls,
            parts,
            model,
            ..
        } = route;
        let reasoning_session = if self.encrypted {
            let counters = &app.metrics.reasoning;
            // Pin one immutable keyring for the entire request, including SSE completion.
            let keys = app
                .reasoning_keys
                .as_ref()
                .ok_or_else(|| {
                    counters.unavailable.fetch_add(1, Ordering::Relaxed);
                    reasoning_tokens::unavailable()
                })?
                .load_full();
            let caller_id = match caller.as_ref() {
                // Registered ingress sources already passed listener, peer, path and
                // model ACLs. Model-scoped inline tokens grant no stored history access.
                Some(c)
                    if keys.model_scope() || (public_tls && c.auth == "key" && !c.ephemeral()) =>
                {
                    format!("ingress-caller:{}", c.name())
                }
                None => {
                    let tenant = app
                        .prompt_edge_identity
                        .as_ref()
                        .and_then(|identity| identity.tenant(&parts.headers))
                        .ok_or_else(|| counters.denied())?;
                    format!("signed-edge:{}", tenant.1)
                }
                _ => return Err(counters.denied()),
            };
            Some(keys.session(
                &caller_id,
                model,
                bound_scope,
                reasoning_tokens::requested(body),
                counters.clone(),
            )?)
        } else {
            None
        };
        Ok(reasoning_session)
    }
}
