"""Project Dynamo measured events and validate native Router stream terminals.

Only protocol-owned fields are touched. Tool arguments, schemas and user text
are never recursively rewritten. Counts are cumulative backend facts.
"""
from copy import deepcopy
import json


class BackendProtocolError(ValueError):
    pass


def count(value):
    if type(value) is not int or value < 0:
        raise BackendProtocolError("missing or invalid measured usage")
    return value


def clean_optional(usage):
    for field in ("completion_tokens_details", "output_tokens_details"):
        details = usage.get(field)
        if isinstance(details, dict) and details.get("reasoning_tokens") is None:
            details.pop("reasoning_tokens", None)
            if not details:
                usage.pop(field, None)


def measured_usage(value, endpoint, deepseek=False):
    if not isinstance(value, dict):
        raise BackendProtocolError("missing measured usage")
    usage = deepcopy(value)
    if endpoint == "messages":
        count(usage.get("input_tokens"))
        count(usage.get("cache_read_input_tokens"))
        count(usage.get("output_tokens"))
        if usage.get("cache_creation_input_tokens") is None:
            if deepseek:
                # DeepSeek defines this Anthropic billing category as zero:
                # caching is automatic, with no explicit cache-creation charge.
                # This is not an estimate of physical KV writes.
                usage["cache_creation_input_tokens"] = 0
            else:
                usage.pop("cache_creation_input_tokens", None)
        else:
            count(usage["cache_creation_input_tokens"])
        usage.pop("total_tokens", None)
    else:
        prompt = "prompt_tokens" if endpoint == "chat/completions" else "input_tokens"
        output = "completion_tokens" if endpoint == "chat/completions" else "output_tokens"
        total, generated = count(usage.get(prompt)), count(usage.get(output))
        cached = count((usage.get(prompt + "_details") or {}).get("cached_tokens"))
        if cached > total or count(usage.get("total_tokens")) != total + generated:
            raise BackendProtocolError("inconsistent measured usage")
        if deepseek and endpoint == "chat/completions":
            usage.update(prompt_cache_hit_tokens=cached, prompt_cache_miss_tokens=total - cached)
    clean_optional(usage)
    return usage


def reasoning_fields(message, deepseek):
    if not deepseek or not isinstance(message, dict):
        return
    for key in ("reasoning", "reasoning_content"):
        if message.get(key) in (None, ""):
            message.pop(key, None)
    if message.get("reasoning_content"):
        message.setdefault("reasoning", message["reasoning_content"])


def message_stop_fields(value):
    # The public Messages schema requires the nullable field even when the
    # backend serializer omits None. A matched stop must remain an engine fact.
    if value.get("stop_reason") == "stop_sequence":
        if not isinstance(value.get("stop_sequence"), str) or not value["stop_sequence"]:
            raise BackendProtocolError("missing matched stop sequence")
    else:
        value.setdefault("stop_sequence", None)


def project_response(value, endpoint, deepseek=False):
    value = deepcopy(value)
    if not isinstance(value, dict) or value.get("error"):
        raise BackendProtocolError("invalid backend response")
    value["usage"] = measured_usage(value.get("usage"), endpoint, deepseek)
    if endpoint == "chat/completions":
        for choice in value.get("choices", []):
            reasoning_fields(choice.get("message"), deepseek)
    elif endpoint == "responses" and isinstance(value.get("created_at"), (int, float)):
        value["created_at"] = int(value["created_at"])
    elif endpoint == "messages" and deepseek:
        message_stop_fields(value)
    return value


def encode_event(event, value):
    prefix = f"event: {event}\n" if event else ""
    data = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    return (prefix + "data: " + data + "\n\n").encode()


class SSEProjection:
    def __init__(self, endpoint, *, deepseek=False, include_usage=False, max_bytes=64 * 1024 * 1024,
                 on_response=None, require_measured_usage=True, response_metadata=None, cache_writes=None):
        self.endpoint, self.deepseek, self.include_usage = endpoint, deepseek, include_usage
        self.max_bytes, self.on_response = max_bytes, on_response
        self.require_measured_usage = require_measured_usage
        self.response_metadata = response_metadata or {}
        self.cache_writes = cache_writes
        self.pending = bytearray()
        self.held = []
        self.held_bytes = 0
        self.usage = None
        self.started = False
        self.terminal = False
        self.failed = False

    def _hold(self, event, value):
        self.held_bytes += len(encode_event(event, value))
        if self.held_bytes > self.max_bytes:
            raise BackendProtocolError("unmeasured stream exceeded buffer limit")
        self.held.append((event, value))

    def feed(self, chunk, *, final=False):
        self.pending.extend(chunk)
        self.pending[:] = self.pending.replace(b"\r\n", b"\n")
        if len(self.pending) > self.max_bytes:
            raise BackendProtocolError("backend event exceeded buffer limit")
        result = bytearray()
        start = 0
        while (end := self.pending.find(b"\n\n", start)) != -1:
            result.extend(self.frame(self.pending[start:end]))
            start = end + 2
        if start:
            del self.pending[:start]
        if final and (self.pending.strip() or not self.terminal):
            raise BackendProtocolError("backend stream ended without a valid terminal")
        return bytes(result)

    def frame(self, raw):
        event, data = "", []
        for line in raw.decode("utf-8").splitlines():
            if line.startswith("event:"):
                event = line[6:].strip()
            elif line.startswith("data:"):
                data.append(line[5:].lstrip(" "))
        if not data:
            return b""
        text = "\n".join(data)
        value = text if text == "[DONE]" else json.loads(text)
        if self.endpoint == 'chat/completions':
            from .shim_cache_usage import project_chat_cache_writes
            project_chat_cache_writes(value, self.cache_writes)
        return self.event(event, value)

    def event(self, event, value):
        if self.terminal:
            # Dynamo's shared SSE transport may append this framing sentinel
            # after a native Responses terminal (or after an error).
            if value == "[DONE]" and (self.endpoint != "chat/completions" or self.failed):
                return b""
            raise BackendProtocolError("backend emitted events after terminal")
        if value == "[DONE]":
            if self.endpoint != "chat/completions" or not self.held or self.usage is None:
                raise BackendProtocolError("chat ended without measured terminal")
            result = bytearray()
            usage = measured_usage(self.usage, self.endpoint, self.deepseek)
            for index, (name, terminal) in enumerate(self.held):
                terminal.pop("usage", None)
                if self.deepseek and index == len(self.held) - 1:
                    terminal["usage"] = usage
                elif self.include_usage:
                    terminal["usage"] = None
                result.extend(encode_event(name, terminal))
            if not self.deepseek and self.include_usage:
                result.extend(encode_event("", {**self.held[-1][1], "choices": [], "usage": usage}))
            self.held.clear()
            self.terminal = True
            result.extend(encode_event("", "[DONE]"))
            return bytes(result)
        if not isinstance(value, dict):
            raise BackendProtocolError("invalid backend event")
        if value.get("error") or value.get("type") in ("error", "response.failed"):
            # Existing gateway sanitization owns the public error text.
            from .shim import _san_event
            _san_event(value)
            self.failed = self.terminal = True
            return encode_event(event, value)
        if self.endpoint == "chat/completions":
            usage = value.get("usage")
            if isinstance(usage, dict):
                self.usage = usage
            choices = value.get("choices", [])
            if not choices:
                return b""
            for choice in choices:
                reasoning_fields(choice.get("delta"), self.deepseek)
            ends = [c for c in choices if c.get("finish_reason") is not None]
            live = [c for c in choices if c.get("finish_reason") is None]
            if ends:
                self._hold(event, {**value, "choices": ends})
            if not live:
                return b""
            value = {**value, "choices": live}
            value.pop("usage", None)
            if self.include_usage:
                value["usage"] = None
            return encode_event(event, value)
        if self.endpoint == "responses":
            response = value.get("response")
            if isinstance(response, dict):
                response.update(self.response_metadata)
                if response.get("usage") is not None and self.require_measured_usage:
                    response["usage"] = measured_usage(response["usage"], self.endpoint)
                if isinstance(response.get("created_at"), (int, float)):
                    response["created_at"] = int(response["created_at"])
            if value.get("type") in ("response.completed", "response.incomplete"):
                if self.require_measured_usage:
                    value["response"] = project_response(response, self.endpoint)
                if self.on_response:
                    self.on_response(value["response"])
                self.terminal = True
            return encode_event(event, value)
        kind = value.get("type")
        if self.deepseek and kind in ("message_start", "message_delta"):
            message_stop_fields(value["message" if kind == "message_start" else "delta"])
        measured = value.get("usage")
        if kind == "message_start":
            measured = value.get("message", {}).get("usage")
        if isinstance(measured, dict):
            self.usage = measured_usage(measured, "messages", self.deepseek)
        if not self.started:
            self._hold(event, value)
            if self.usage is None:
                return b""
            if not self.held or self.held[0][1].get("type") != "message_start":
                raise BackendProtocolError("missing message_start")
            start = self.held[0][1]["message"]
            start["usage"] = deepcopy(self.usage)
            self.started = True
            held, self.held = self.held, []
            result = bytearray()
            for name, item in held:
                if item.get("type") == "content_block_delta":
                    item.pop("usage", None)
                elif item.get("type") == "message_delta":
                    item["usage"] = deepcopy(self.usage)
                result.extend(encode_event(name, item))
            return bytes(result)
        if kind == "content_block_delta":
            value.pop("usage", None)
        if kind == "message_delta" and self.usage is not None:
            value["usage"] = self.usage
        if kind == "message_stop":
            if self.usage is None:
                raise BackendProtocolError("message ended without measured usage")
            self.terminal = True
        return encode_event(event, value)


class NativeSSEGuard(SSEProjection):
    """Check native terminals without moving, requiring, or inventing usage.

    Share the bounded, incremental SSE framing reader with Dynamo projection;
    Router already owns its public event payloads. Optional usage stays optional.
    """
    def __init__(self, endpoint, **kwargs):
        super().__init__(endpoint, require_measured_usage=False, **kwargs)
        self.active_choices = set()
        self.finished_choices = set()
        self.message_stopped = False

    def frame(self, raw):
        result = super().frame(raw)
        # Native streams may use comments to keep an idle connection alive.
        # Retain SSE IDs/retry hints too; only JSON protocol fields are checked.
        lines = raw.split(b'\n')
        metadata = b'\n'.join(line for line in lines
                              if line.startswith((b':', b'id:', b'retry:')) or line in (b'id', b'retry'))
        if metadata and (result or not any(line.startswith(b'data:') for line in lines)):
            return metadata + b'\n' + (result or b'\n')
        return result

    def event(self, event, value):
        if self.terminal:
            if value == '[DONE]' and self.failed:
                return b''
            raise BackendProtocolError('backend emitted events after terminal')
        if value == '[DONE]':
            if self.endpoint != 'chat/completions' or not self.finished_choices or self.active_choices:
                raise BackendProtocolError('chat ended without finished choices')
            self.terminal = True
            return encode_event(event, value)
        if not isinstance(value, dict):
            raise BackendProtocolError('invalid backend event')
        kind = value.get('type')
        response = value.get('response')
        if (value.get('error') or value.get('object') == 'error' or kind in ('error', 'response.failed')
                or isinstance(response, dict) and response.get('status') == 'failed'):
            from .shim import _san_event
            _san_event(value)
            self.failed = self.terminal = True
            return encode_event(event, value)
        if self.endpoint == 'chat/completions':
            choices = value.get('choices')
            if not isinstance(choices, list):
                raise BackendProtocolError('invalid chat choices')
            for choice in choices:
                if not isinstance(choice, dict) or type(choice.get('index')) is not int or choice['index'] < 0:
                    raise BackendProtocolError('invalid chat choice index')
                index = choice['index']
                if index in self.finished_choices:
                    raise BackendProtocolError('chat choice continued after finish')
                reason = choice.get('finish_reason')
                if reason is None:
                    self.active_choices.add(index)
                elif isinstance(reason, str) and reason:
                    self.finished_choices.add(index)
                    self.active_choices.discard(index)
                else:
                    raise BackendProtocolError('invalid chat finish reason')
        elif self.endpoint == 'responses':
            if isinstance(response, dict) and isinstance(response.get('created_at'), (int, float)):
                response['created_at'] = int(response['created_at'])
            if kind in ('response.completed', 'response.incomplete'):
                if not isinstance(response, dict) or response.get('status') != kind.removeprefix('response.'):
                    raise BackendProtocolError('invalid response terminal')
                self.terminal = True
        elif self.endpoint == 'messages':
            if kind == 'message_start':
                if self.started or not isinstance(value.get('message'), dict):
                    raise BackendProtocolError('invalid message_start')
                self.started = True
            elif kind != 'ping' and not self.started:
                raise BackendProtocolError('missing message_start')
            if kind == 'message_delta':
                reason = (value.get('delta') or {}).get('stop_reason')
                if reason is not None:
                    if not isinstance(reason, str) or not reason:
                        raise BackendProtocolError('invalid message stop reason')
                    self.message_stopped = True
            if kind == 'message_stop':
                if not self.message_stopped:
                    raise BackendProtocolError('message ended without stop reason')
                self.terminal = True
        return encode_event(event, value)
