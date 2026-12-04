"""Explicit, opt-in HTTP bindings for the shared Router and Dynamo branches.

These internal listeners require an ingress-isolated trusted tenant. Customer
authentication remains at the existing public ingress, never in client headers.
Legacy bindings keep their existing path in shim.py.
"""
import asyncio
from copy import deepcopy
import json
import os
from pathlib import Path

from aiohttp import ClientSession, ClientTimeout, web

from .responses_tools import CompatError, prepare as prepare_tools
from .shim_backend import BackendPolicy, prepare_backend_request
from .shim_binding import BackendBinding, BindingConfig, TrustedRequestContext, _opaque_id
from .shim_history import LocalResponseHistory
from .shim_media_adapter import ShimMediaError
from .shim_projection import BackendProtocolError, SSEProjection, project_response
from .shim_protocol import ProtocolError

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
        endpoint = request.path.removeprefix("/v1/")
        config = rules["backend_bindings"][model]
        resp = None
        upstream = ""
        rewrites = ["backend-contract"]
        try:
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
                dynamo_chat_video=config.get("dynamo_chat_video", False))
            if endpoint not in policy.endpoints:
                error = ProtocolError(None, "This endpoint is not enabled for this model.")
                error.status = 404
                raise error
            if dynamo and not policy.measured_usage:
                raise ValueError("public Dynamo binding requires measured usage")
            if not rules.get("model_routes", {}).get(model):
                raise ValueError("contract binding requires an explicit model route")
            identity = TrustedRequestContext(self.tenant, request_id)
            scope = _opaque_id(self.key, "response-history", self.tenant, selected.namespace,
                               selected.profile, selected.version, selected.binding_id)
            store, previous = False, None
            body = deepcopy(body)
            if endpoint == "responses" and policy.responses_history == "shim":
                for field in ("conversation", "previous_input_messages"):
                    if body.get(field) is not None:
                        raise ProtocolError(field, "This history parameter is not supported by the selected binding.")
                if config.get("history_store") == "local":
                    body, store, previous = self.history.prepare(body, scope)
                elif body.get("store") is not False or body.get("previous_response_id") is not None:
                    raise ValueError("shared Responses history is not configured")
                else:
                    body.pop("previous_response_id", None)
                body.pop("previous_input_messages", None)
            budget = config.get("timeout_seconds")
            if budget is not None and (type(budget) not in (int, float) or not 0 < budget <= 86400):
                raise ValueError("invalid binding deadline")
            async with timeout(budget):
                prepared = await prepare_backend_request(body, endpoint, policy, identity, [],
                    request.app[legacy.MEDIA], authorized_history_expanded=policy.responses_history == "shim")
                body = prepared.body
                history_input = deepcopy(body)
                if target == "router-contract":
                    body["cache_salt"] = _opaque_id(self.key, "cache-namespace", self.tenant, selected.namespace)
                restore = None
                if endpoint == "responses" and config.get("responses_tools_compat", True):
                    body, restore, tool_rewrites = prepare_tools(body)
                    rewrites.extend(tool_rewrites)
                upstream = legacy.route_for(model, rules, prepared.bound.session_id or "")
                nominated = {x.strip().lower() for line in request.headers.getall("Connection", []) for x in line.split(",")}
                denied = legacy.HOP | nominated | {"authorization", "x-api-key", "accept-encoding"}
                fwd = {k: v for k, v in request.headers.items() if k.lower() not in denied
                       and not k.lower().replace("_", "-").startswith(("x-dynamo-", "x-media-"))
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

                async with ClientSession(timeout=ClientTimeout(total=None, sock_connect=10)) as session:
                    async with session.post(upstream + request.path, json=body, headers=fwd, allow_redirects=False) as up:
                        headers = {k: v for k, v in up.headers.items()
                                   if k.lower() not in legacy.HOP | {"server", "content-encoding"}}
                        headers.update(legacy._shim_headers(request, rewrites, upstream))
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
                        is_sse = up.headers.get("Content-Type", "").lower().startswith("text/event-stream")
                        deepseek = model.lower() in ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash", "deepseek-4.1-flash")
                        if not is_sse:
                            data = bytearray()
                            async for chunk in up.content.iter_any():
                                data.extend(chunk)
                                if len(data) > 64 * 1024 * 1024:
                                    raise BackendProtocolError("backend response exceeded buffer limit")
                            value = json.loads(data)
                            if dynamo:
                                value = project_response(value, endpoint, deepseek)
                            if restore is not None:
                                value = restore.restore_response(value)
                            if endpoint == "responses" and policy.responses_history == "shim":
                                complete(value)
                            return web.json_response(value, status=up.status, headers={k: v for k, v in headers.items()
                                if k.lower() != "content-type"})
                        resp = web.StreamResponse(status=up.status, headers=headers)
                        await resp.prepare(request)
                        shim_history = endpoint == "responses" and policy.responses_history == "shim"
                        if dynamo or shim_history:
                            projector = SSEProjection(endpoint, deepseek=deepseek,
                                include_usage=(body.get("stream_options") or {}).get("include_usage") is True,
                                on_response=complete if shim_history else None,
                                require_measured_usage=dynamo,
                                response_metadata={"previous_response_id": previous, "store": store}
                                    if shim_history else None)
                            async for chunk in up.content.iter_any():
                                if restore is not None:
                                    chunk = restore.feed_sse(chunk)
                                data = projector.feed(chunk)
                                if data:
                                    await resp.write(data)
                            tail = restore.feed_sse(b"", final=True) if restore is not None else b""
                            data = projector.feed(tail, final=True)
                            if data:
                                await resp.write(data)
                        else:
                            # Router already emits its native public wire. Its
                            # response-tools transform still needs full frames.
                            pending = b""
                            async for chunk in up.content.iter_any():
                                if restore is not None:
                                    chunk = restore.feed_sse(chunk)
                                pending += chunk
                                cut = pending.rfind(b"\n")
                                if cut >= 0:
                                    await resp.write(legacy._san_sse(legacy._fix_created(pending[:cut + 1]), request.path))
                                    pending = pending[cut + 1:]
                                if len(pending) > 64 * 1024 * 1024:
                                    raise BackendProtocolError("backend event exceeded buffer limit")
                            if restore is not None:
                                pending += restore.feed_sse(b"", final=True)
                            if pending:
                                await resp.write(legacy._san_sse(legacy._fix_created(pending), request.path))
                        await resp.write_eof()
                        return resp
        except asyncio.CancelledError:
            raise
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
            value = legacy._err_obj(request.path, "invalid_request_error", error.code,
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
