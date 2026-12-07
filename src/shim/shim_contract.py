"""Explicit, opt-in HTTP bindings for the shared Router and Dynamo branches.

These internal listeners require an ingress-isolated trusted tenant. Customer
authentication remains at the existing public ingress, never in client headers.
Legacy bindings keep their existing path in shim.py.
"""
import asyncio
from copy import deepcopy
import json
import os
import time
from pathlib import Path

from aiohttp import ClientTimeout, web

from .responses_tools import CompatError, prepare as prepare_tools
from .shim_backend import BackendPolicy, prepare_backend_request
from .shim_binding import BackendBinding, BindingConfig, TrustedRequestContext, _opaque_id
from .shim_history import LocalResponseHistory
from .response_history import HistoryError, HistoryEvents, HistoryTurn, is_shim_id, missing, unavailable
from .shim_media_adapter import ShimMediaError
from .shim_cache_usage import cache_writes_from_headers, project_chat_cache_writes
from .shim_projection import BackendProtocolError, NativeSSEGuard, SSEProjection, project_response
from .shim_protocol import ProtocolError
from .shim_session import logical_session_key
from .transport import UPSTREAM, stream_chunks
from . import kimi_policy

try:
    from asyncio import timeout
except ImportError:
    from async_timeout import timeout

CONTRACT = web.AppKey("contract_gateway", object)


def resolved_model(body, rules):
    model = body.get("model") if isinstance(body, dict) else None
    if not isinstance(model, str):
        return model
    for alias, target in (rules.get("model_alias") or {}).items():
        if model.lower() == alias.lower():
            model = target
            break
    for canonical in {*rules.get("backend_bindings", {}), *rules.get("model_routes", {})}:
        if model.lower() == canonical.lower():
            return canonical
    return model


class ContractGateway:
    def __init__(self):
        self.tenant = os.environ.get("SHIM_BINDING_TENANT")
        path = os.environ.get("SHIM_BINDING_KEY_FILE")
        self.key = Path(path).read_bytes() if path else None
        if self.key is not None and not 32 <= len(self.key) <= 4096:
            raise ValueError("binding key must contain 32–4096 bytes")
        self.history = LocalResponseHistory()

    async def handle(self, request, body, model, rules, request_id):
        from . import shim as legacy
        started, status = time.monotonic(), 502
        observation = {"body": body, "upstream": "-", "rewrites": ["backend-contract"]}
        try:
            response = await self._handle(request, body, model, rules, request_id, observation)
            status = response.status
            if not response.prepared:
                response.headers["X-Request-ID"] = request_id
            return response
        except asyncio.CancelledError:
            status = 499
            raise
        finally:
            # Keep the deployed exporter format, including inbytes at the end.
            value = observation["body"]
            token_limit = value.get("max_tokens") or value.get("max_completion_tokens") or value.get("max_output_tokens") or "-"
            clean = lambda value: legacy._hval(str(value)).replace("\n", " ").replace("\r", " ")
            legacy.log(f"{request.method} {request.path} model={clean(model)} -> {observation['upstream']} "
                       f"ua={clean((request.headers.get('User-Agent', '').split() or ['-'])[0])} status={status} "
                       f"dur={time.monotonic()-started:.1f}s rw={','.join(observation['rewrites']) or '-'} "
                       f"src={request.remote or '-'} xff={clean(request.headers.get('X-Forwarded-For', '-') or '-')} "
                       f"stream={int(bool(value.get('stream')))} max_tokens={clean(token_limit)} "
                       f"inbytes={len(await request.read())}")

    async def _handle(self, request, body, model, rules, request_id, observation):
        from . import shim as legacy
        endpoint = request.path.removeprefix("/v1/")
        config = rules["backend_bindings"][model]
        resp = None
        upstream = ""
        rewrites = observation["rewrites"]
        try:
            if model == kimi_policy.MODEL and len(await request.read()) > kimi_policy.MAX_BODY_BYTES:
                error = ProtocolError(None, "Request body exceeds the 150 MB limit.")
                error.status = 413
                error.error["error"]["code"] = "request_too_large"
                raise error
            if not self.tenant or self.key is None:
                raise ValueError("contract binding requires trusted ingress tenant and key")
            if not isinstance(config, dict):
                raise ValueError("invalid binding config")
            target = config["target"]
            dynamo = target == "dynamo-contract"
            media_owner = config.get("media_owner", "backend" if target == "legacy" else "worker")
            if target != "legacy" and media_owner != "worker":
                raise ValueError("contract bindings require Shim-owned media preprocessing")
            selected = BackendBinding(config.get("id", model), "dynamo" if dynamo else "legacy",
                model, config["profile"], config["version"], config["namespace"])
            policy = BackendPolicy(BindingConfig(selected, dynamo, dynamo, self.key), target,
                frozenset(config["endpoints"]), media_owner=media_owner,
                router_media_disabled=config.get("router_media_disabled", False),
                responses_history=config.get("responses_history",
                    "stateless" if model == "kimi-k3.1-pro" else "backend"),
                measured_usage=config.get("measured_usage", False),
                kimi_default_stream_usage=config.get("kimi_stream_include_usage", False),
                dynamo_chat_video=config.get("dynamo_chat_video", False),
                max_stop_sequences=config.get("max_stop_sequences"),
                responses_effort_in_template=config.get("responses_effort_in_template", False))
            if endpoint not in policy.endpoints:
                error = ProtocolError(None, "This endpoint is not enabled for this model.")
                error.status = 404
                raise error
            if dynamo and not policy.measured_usage:
                raise ValueError("public Dynamo binding requires measured usage")
            if not rules.get("model_routes", {}).get(model):
                raise ValueError("contract binding requires an explicit model route")
            session_header = config.get('session_affinity_header')
            if session_header is not None and not dynamo:
                raise ValueError('session_affinity_header requires a Dynamo binding')
            identity = TrustedRequestContext(self.tenant, request_id,
                logical_session_key(request.headers, session_header))
            scope = _opaque_id(self.key, "response-history", self.tenant, selected.namespace,
                               selected.profile, selected.version, selected.binding_id)
            store, previous, history_turn = False, None, None
            budget = config.get("timeout_seconds")
            if budget is not None and (type(budget) not in (int, float) or not 0 < budget <= 86400):
                raise ValueError("invalid binding deadline")
            # Bound the silent preparation/first-header phase as well as reads
            # from the backend. Disable this timer once headers arrive; the
            # per-read timeout below then permits arbitrarily long active SSE.
            async with timeout(budget), timeout(kimi_policy.IDLE_TIMEOUT if model == kimi_policy.MODEL else None) as first_response:
                if endpoint == "responses" and is_shim_id(body.get("previous_response_id")) and policy.responses_history != "shim":
                    # A Shim ID can never fall through to a backend's native owner.
                    raise missing()
                if endpoint == "responses" and policy.responses_history == "shim":
                    for field in ("conversation", "previous_input_messages"):
                        if body.get(field) is not None:
                            raise ProtocolError(field, "This history parameter is not supported by the selected binding.")
                    if config.get("history_store") == "local":
                        from .server import worker_count
                        if worker_count() > 1:
                            raise ValueError("multiple workers require shared Responses history")
                        body, store, previous = self.history.prepare(body, scope)
                    else:
                        if config.get("history_store", "shared") != "shared":
                            raise ValueError("unknown Responses history store")
                        history = request.app[legacy.HISTORY]
                        enabled = request.app[legacy.HISTORY_MODELS]
                        if history is not None and ("*" in enabled or model.lower() in enabled):
                            history_turn = await HistoryTurn.prepare(history, body, model.lower(), request.headers,
                                trusted_scope=history.digest(b"contract-binding/v1", scope.encode()))
                            if history_turn is not None:
                                store, previous = history_turn.store, history_turn.previous
                        elif body.get("store") is not False or body.get("previous_response_id") is not None:
                            raise unavailable()
                        body.pop("previous_response_id", None)
                    body.pop("previous_input_messages", None)
                prepared = await prepare_backend_request(body, endpoint, policy, identity, [],
                    request.app[legacy.MEDIA], authorized_history_expanded=policy.responses_history == "shim")
                body = prepared.body
                observation["body"] = body
                rewrites.extend(prepared.policy_rewrites)
                rewrites.extend(prepared.media_rewrites)
                history_input = (deepcopy(body) if endpoint == "responses" and store
                                 and history_turn is None else None)
                if target == "router-contract":
                    salt = body.get("cache_salt")
                    if salt is not None and (not isinstance(salt, str) or not salt):
                        raise ProtocolError("cache_salt", "Expected a nonempty string.")
                    scope_parts = (self.tenant, selected.namespace)
                    if salt is not None:
                        scope_parts += ("client-salt", salt)
                    body["cache_salt"] = _opaque_id(self.key, "cache-namespace", *scope_parts)
                restore = None
                if endpoint == "responses" and config.get("responses_tools_compat", True):
                    body, restore, tool_rewrites = prepare_tools(body)
                    rewrites.extend(tool_rewrites)
                upstream = legacy.route_for(model, rules, prepared.bound.session_id or "")
                observation["upstream"] = upstream
                nominated = {x.strip().lower() for line in request.headers.getall("Connection", []) for x in line.split(",")}
                denied = legacy.HOP | nominated | {"authorization", "x-api-key", "accept-encoding"}
                fwd = {k: v for k, v in request.headers.items() if k.lower() not in denied
                       and not k.lower().replace("_", "-").startswith(("x-dynamo-", "x-media-", "x-shim-history-"))
                       and k.lower().replace("_", "-") not in {"x-tenant-id", "x-request-id",
                           "x-claude-code-session-id", "x-claude-code-agent-id", "x-claude-code-parent-agent-id",
                           "thread-id", "x-codex-parent-thread-id", "x-session-id", "x-parent-session-id"}}
                fwd.update(prepared.bound.headers)
                fwd.update({"Accept-Encoding": "identity", "X-Request-ID": request_id})
                credential_env = config.get("upstream_api_key_env")
                if credential_env:
                    credential = os.environ.get(credential_env)
                    if not credential:
                        raise ValueError("upstream service credential is unavailable")
                    fwd["Authorization"] = "Bearer " + credential

                def complete(response):
                    response["previous_response_id"] = previous
                    response["store"] = store
                    if store:
                        self.history.remember(scope, history_input, response)

                read_timeout = kimi_policy.IDLE_TIMEOUT if model == kimi_policy.MODEL else None
                session = request.app[UPSTREAM]
                async with session.post(upstream + request.rel_url.raw_path_qs, json=body, headers=fwd,
                        allow_redirects=False, auto_decompress=True,
                        timeout=ClientTimeout(total=None, sock_connect=10, sock_read=read_timeout)) as up:
                    if hasattr(first_response, 'reschedule'):
                        first_response.reschedule(None)
                    else:  # async-timeout on Python 3.10
                        first_response.reject()
                    headers = {k: v for k, v in up.headers.items()
                               if k.lower() not in legacy.HOP | {"server", "content-encoding"}}
                    headers.update(legacy._shim_headers(request, rewrites, upstream))
                    headers["X-Request-ID"] = request_id
                    if not 200 <= up.status < 300:
                        raw = await up.content.read(legacy._ERR_READ_MAX)
                        status, value, _ = legacy._neutral_error(up.status, raw, request.path)
                        if up.status == 400:
                            try:
                                from .shim_backend import add_upstream_400_metadata
                                value["error"] = add_upstream_400_metadata(value["error"], 400,
                                    json.loads(raw), prepared)
                            except (ValueError, TypeError):
                                pass
                        return web.json_response(value, status=status, headers={k: v for k, v in headers.items()
                            if k.lower() != "content-type"})
                    cache_writes = (cache_writes_from_headers(up.headers)
                        if model.lower() == 'kimi-k3.1-pro' and endpoint == 'chat/completions' else None)
                    is_sse = up.headers.get("Content-Type", "").lower().startswith("text/event-stream")
                    deepseek = model.lower() in ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash", "deepseek-4.1-flash")
                    if not is_sse:
                        data = bytearray()
                        async for chunk in stream_chunks(up.content):
                            data.extend(chunk)
                            if len(data) > 64 * 1024 * 1024:
                                raise BackendProtocolError("backend response exceeded buffer limit")
                        value = json.loads(data)
                        if dynamo:
                            value = project_response(value, endpoint, deepseek)
                        project_chat_cache_writes(value, cache_writes)
                        if restore is not None:
                            value = restore.restore_response(value)
                        if endpoint == "responses" and policy.responses_history == "shim":
                            if history_turn is not None:
                                value = history_turn.project(value)
                                await history_turn.persist(value)
                            else:
                                complete(value)
                        return web.json_response(value, status=up.status, headers={k: v for k, v in headers.items()
                            if k.lower() != "content-type"})
                    resp = web.StreamResponse(status=up.status, headers=headers)
                    await resp.prepare(request)
                    shim_history = endpoint == "responses" and policy.responses_history == "shim"
                    if dynamo or shim_history:
                        capture = HistoryEvents(history_turn) if history_turn is not None else None
                        projector = SSEProjection(endpoint, deepseek=deepseek, cache_writes=cache_writes,
                            include_usage=(body.get("stream_options") or {}).get("include_usage") is True,
                            on_response=complete if shim_history and capture is None else None,
                            require_measured_usage=dynamo,
                            response_metadata={"previous_response_id": previous, "store": store}
                                if shim_history and capture is None else None)
                        async for chunk in stream_chunks(up.content):
                            if restore is not None:
                                chunk = restore.feed_sse(chunk)
                            data = projector.feed(chunk)
                            if capture is not None:
                                data = capture.feed(data)
                            if data:
                                await resp.write(data)
                        tail = restore.feed_sse(b"", final=True) if restore is not None else b""
                        data = projector.feed(tail, final=True)
                        if capture is not None:
                            data = capture.feed(data)
                        if data:
                            await resp.write(data)
                        if capture is not None:
                            data = await capture.finish()
                            if data:
                                await resp.write(data)
                    else:
                        # Preserve Router's native field/usage policy, while
                        # checking that an HTTP EOF is a protocol completion.
                        guard = NativeSSEGuard(endpoint, cache_writes=cache_writes)
                        async for chunk in stream_chunks(up.content):
                            if restore is not None:
                                chunk = restore.feed_sse(chunk)
                            data = guard.feed(chunk)
                            if data:
                                await resp.write(data)
                        tail = restore.feed_sse(b"", final=True) if restore is not None else b""
                        data = guard.feed(tail, final=True)
                        if data:
                            await resp.write(data)
                    await resp.write_eof()
                    return resp
        except asyncio.CancelledError:
            raise
        except HistoryError as error:
            if resp is not None and resp.prepared:
                await resp.write(b"event: error\ndata: " + json.dumps({"type": "error", "code": error.code,
                    "message": str(error), "param": error.param, "request_id": request_id}).encode() + b"\n\n")
                await resp.write_eof()
                return resp
            return legacy.history_error(request, error, request_id)
        except (ProtocolError, CompatError) as error:
            if resp is not None and resp.prepared:
                await resp.write(legacy._neutral_stream_error(request.path) + b"\n\n")
                await resp.write_eof()
                return resp
            detail = error.error["error"]
            value = legacy._err_obj(request.path, "invalid_request_error", detail["code"],
                                    detail["message"], detail.get("param"))
            return web.json_response(value, status=getattr(error, "status", 400))
        except ShimMediaError as error:
            typ = "rate_limit_error" if error.status == 429 else "server_error" if error.status >= 500 else "invalid_request_error"
            value = legacy._err_obj(request.path, typ, error.code,
                                    error.code.replace("_", " "), error.location)
            return web.json_response(value, status=error.status)
        except Exception as error:
            status = 504 if isinstance(error, (TimeoutError, asyncio.TimeoutError)) else 502
            code = "upstream_timeout" if status == 504 else "upstream_error"
            reason = str(error) if isinstance(error, BackendProtocolError) else ""
            legacy.log(f"CONTRACT-ERROR request_id={request_id} kind={type(error).__name__} reason={reason}")
            if resp is not None and resp.prepared:
                await resp.write(legacy._neutral_stream_error(request.path) + b"\n\n")
                await resp.write_eof()
                return resp
            return web.json_response(legacy._err_obj(request.path, "server_error", code,
                "The upstream service could not complete this request.", None), status=status)
