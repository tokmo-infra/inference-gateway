"""Request-local Responses tool compatibility for a function-only inference backend.

This adapter never executes a tool. It translates client-executed tools and returns
their calls to the client. Unsupported execution/constraint semantics fail closed.
No customer text appears in exception messages. SSE events and function wrappers
are bounded; a truncated or inconsistent translated stream raises CompatError.
"""
import base64
import copy
import hashlib
import json
import re
from collections import deque
from .apply_patch_grammar import GrammarError, prepare_format


MAX_EVENT_BYTES = 32 * 1024 * 1024
MAX_ARGUMENT_BYTES = 4 * 1024 * 1024
MAX_TOTAL_ARGUMENT_BYTES = 16 * 1024 * 1024
MAX_CALLS = 256
MAX_TOOLS = 512
_NAME = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
_FRAME_END = re.compile(rb"\r?\n\r?\n")
_MISSING = object()


class _DeferredEvent:
    """A local_shell added item needs a complete action before it is legal."""
    def __init__(self):
        self.ready = False
        self.event = None


class CompatError(Exception):
    def __init__(self, message, param="tools", code="unsupported_parameter",
                 error_type="invalid_request_error"):
        super().__init__(message)
        self.error = {"error": {"message": message, "type": error_type,
                                "param": param, "code": code}}


def _bad_stream():
    return CompatError("The upstream Responses tool stream is invalid or incomplete.",
                       None, "responses_compatibility_error", "server_error")


def _unsupported():
    return CompatError("This service supports function tools, namespace function/custom tools, "
                       "text custom tools, the allowlisted apply_patch grammar and client-executed "
                       "local_shell. The requested tool "
                       "type or advanced tool constraint is not supported.")


def _dumps(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def _name(value):
    if not isinstance(value, str) or not _NAME.fullmatch(value):
        raise CompatError("Tool and namespace names must contain 1-64 letters, digits, "
                          "underscores or hyphens.", code="invalid_value")
    return value


def _alias(kind, namespace, name):
    # Full 256-bit digest, with a legal, recognizable prefix; stable across turns.
    digest = hashlib.sha256(_dumps([kind, namespace, name]).encode()).digest()
    return "rt_" + base64.b32encode(digest).decode().rstrip("=").lower()


def _call_signature(item):
    # Compare values visible to the client, without retaining another copy of
    # potentially large tool text. JSON object key order has no semantic effect.
    fields = ("type", "id", "call_id", "name", "namespace", "arguments", "input", "action")
    canonical = json.dumps({k: item[k] for k in fields if k in item}, ensure_ascii=False,
                           sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(canonical.encode()).hexdigest()


def _check_fields(obj, allowed):
    if set(obj) - set(allowed):
        raise _unsupported()


def _shell_action(action, request=False):
    fail = lambda: CompatError("local_shell action must be a complete exec action.",
                                "input", "invalid_value") if request else _bad_stream()
    if not isinstance(action, dict) or set(action) - {
            "type", "command", "env", "timeout_ms", "user", "working_directory"}:
        raise fail()
    if action.get("type") != "exec" or not isinstance(action.get("command"), list):
        raise fail()
    if not action["command"] or any(not isinstance(x, str) for x in action["command"]):
        raise fail()
    if not isinstance(action.get("env"), dict) or any(
            not isinstance(k, str) or not isinstance(v, str) for k, v in action["env"].items()):
        raise fail()
    for key in ("user", "working_directory"):
        if key in action and action[key] is not None and not isinstance(action[key], str):
            raise fail()
    if "timeout_ms" in action and action["timeout_ms"] is not None and (
            type(action["timeout_ms"]) is not int or action["timeout_ms"] < 0):
        raise fail()
    return action


_SHELL_PARAMETERS = {
    "type": "object", "properties": {"action": {
        "type": "object", "properties": {
            "type": {"type": "string", "enum": ["exec"]},
            "command": {"type": "array", "items": {"type": "string"}, "minItems": 1},
            "env": {"type": "object", "additionalProperties": {"type": "string"}},
            "timeout_ms": {"type": ["integer", "null"], "minimum": 0},
            "user": {"type": ["string", "null"]},
            "working_directory": {"type": ["string", "null"]}},
        "required": ["type", "command", "env"], "additionalProperties": False}},
    "required": ["action"], "additionalProperties": False}


class ToolAdapter:
    def __init__(self, original):
        self.original_tools = copy.deepcopy(original.get("tools", _MISSING)) if "tools" in original else _MISSING
        self.original_choice = copy.deepcopy(original.get("tool_choice", _MISSING)) if "tool_choice" in original else _MISSING
        self.specs = {}              # alias -> (kind, namespace, original name)
        self.active = set()          # only tools declared in this request may be called
        self.validators = {}         # explicitly supported custom grammar validators
        self.plain_names = set()
        self.pending = bytearray()
        self.calls = {}
        self.indices = {}
        self.argument_bytes = 0
        self.sequence = 0
        self.terminal = False
        self.closed = False
        self.held = deque()
        self.held_bytes = 0

    def register(self, kind, namespace, name, active=False):
        _name(name)
        if namespace is not None:
            _name(namespace)
        spec = (kind, namespace, name)
        alias = _alias(*spec)
        if alias in self.plain_names or (alias in self.specs and self.specs[alias] != spec):
            raise CompatError("Tool names conflict with the compatibility namespace.", code="invalid_value")
        self.specs[alias] = spec
        if active:
            if alias in self.active:
                raise CompatError("Duplicate tool definitions are not supported.", code="invalid_value")
            self.active.add(alias)
        if len(self.specs) > MAX_TOOLS:
            raise CompatError("Too many tool definitions or historical tool names.", code="invalid_value")
        return alias

    def _decode(self, spec, arguments):
        if not isinstance(arguments, str) or len(arguments.encode()) > MAX_ARGUMENT_BYTES:
            raise _bad_stream()
        try:
            obj = json.loads(arguments)
        except (ValueError, TypeError):
            raise _bad_stream() from None
        key = "input" if spec[0] == "custom" else "action"
        if not isinstance(obj, dict) or set(obj) != {key}:
            raise _bad_stream()
        if key == "input" and not isinstance(obj[key], str):
            raise _bad_stream()
        if key == "input":
            validator = self.validators.get(_alias(*spec))
            if validator is not None:
                try:
                    validator(obj[key])
                except GrammarError:
                    raise _bad_stream() from None
        if key == "action":
            _shell_action(obj[key])
        return obj[key]

    def restore_item(self, item, partial=False):
        if not isinstance(item, dict) or item.get("type") != "function_call":
            return copy.deepcopy(item)
        alias = item.get("name")
        if alias not in self.specs:
            if isinstance(alias, str) and alias.startswith("rt_") and alias not in self.plain_names:
                raise _bad_stream()
            return copy.deepcopy(item)
        if alias not in self.active:
            raise _bad_stream()
        kind, namespace, name = spec = self.specs[alias]
        result = copy.deepcopy(item)
        result["name"] = name
        if namespace is not None:
            result["namespace"] = namespace
        else:
            result.pop("namespace", None)
        if kind == "custom":
            result["type"] = "custom_tool_call"
            result["input"] = "" if partial else self._decode(spec, result.get("arguments"))
            result.pop("arguments", None)
        elif kind == "local_shell":
            result["type"] = "local_shell_call"
            result["action"] = self._decode(spec, result.get("arguments"))
            result.pop("arguments", None)
            result.pop("name", None)
            result.pop("namespace", None)
        return result

    def restore_response(self, response):
        if not isinstance(response, dict):
            raise _bad_stream()
        result = copy.deepcopy(response)
        if "output" in result:
            if not isinstance(result["output"], list):
                raise _bad_stream()
            result["output"] = [self.restore_item(x) for x in result["output"]]
        if "tools" in result and self.original_tools is not _MISSING:
            result["tools"] = copy.deepcopy(self.original_tools)
        if "tool_choice" in result and self.original_choice is not _MISSING:
            result["tool_choice"] = copy.deepcopy(self.original_choice)
        return result

    def _start_call(self, event):
        item = event.get("item")
        if not isinstance(item, dict) or item.get("type") != "function_call":
            return None
        alias = item.get("name")
        if alias not in self.specs:
            if isinstance(alias, str) and alias.startswith("rt_") and alias not in self.plain_names:
                raise _bad_stream()
            return None
        if alias not in self.active:
            raise _bad_stream()
        item_id, index = item.get("id"), event.get("output_index")
        if not isinstance(item_id, str) or not item_id or type(index) is not int:
            raise _bad_stream()
        if item_id in self.calls or index in self.indices or len(self.calls) >= MAX_CALLS:
            raise _bad_stream()
        state = {"spec": self.specs[alias], "item": copy.deepcopy(item), "index": index,
                 "args": [], "size": 0, "args_final": None, "finished": False,
                 "added": self.specs[alias][0] != "local_shell"}
        state["item"].pop("arguments", None)
        self.calls[item_id] = state
        self.indices[index] = item_id
        return state

    def _state(self, event):
        item_id = event.get("item_id")
        if item_id is None and isinstance(event.get("item"), dict):
            item_id = event["item"].get("id")
        state = self.calls.get(item_id)
        index = event.get("output_index")
        if state is not None and index is not None and index != state["index"]:
            raise _bad_stream()
        if state is None and index in self.indices:
            # A different item_id must never receive another tool's arguments.
            raise _bad_stream()
        return state

    def _arguments(self, state, arguments):
        if not isinstance(arguments, str):
            raise _bad_stream()
        joined = "".join(state["args"])
        if joined and joined != arguments:
            raise _bad_stream()
        value = self._decode(state["spec"], arguments)
        self.argument_bytes -= state["size"]
        state["args"] = []
        state["size"] = 0
        # Retain only a digest for the final item consistency check, not arguments.
        state["args_final"] = hashlib.sha256(arguments.encode()).hexdigest()
        # The comparison path below hashes the final item, rather than retaining text.
        kind = state["spec"][0]
        item_id, index = state["item"]["id"], state["index"]
        if kind == "custom":
            result = []
            if value:
                result.append({"type": "response.custom_tool_call_input.delta", "item_id": item_id,
                               "output_index": index, "delta": value})
            result.append({"type": "response.custom_tool_call_input.done", "item_id": item_id,
                           "output_index": index, "input": value})
            return result
        item = copy.deepcopy(state["item"])
        item["arguments"] = arguments
        item["status"] = "in_progress"
        state["added"] = True
        deferred = state.pop("deferred")
        deferred.event = {"type": "response.output_item.added", "output_index": index,
                          "item": self.restore_item(item)}
        deferred.ready = True
        return []

    def _finish_arguments(self, state, arguments):
        if state["args_final"] is not None:
            if not isinstance(arguments, str) or hashlib.sha256(arguments.encode()).hexdigest() != state["args_final"]:
                raise _bad_stream()
            return []
        return self._arguments(state, arguments)

    def _translate_event(self, event):
        typ = event.get("type")
        if self.terminal:
            raise _bad_stream()
        if typ == "response.output_item.added":
            state = self._start_call(event)
            if state is not None:
                if state["spec"][0] == "local_shell":
                    state["deferred"] = _DeferredEvent()
                    return [state["deferred"]]
                event["item"] = self.restore_item(event["item"], partial=True)
        elif typ in ("response.function_call_arguments.delta", "response.function_call_arguments.done"):
            state = self._state(event)
            if state is not None and state["spec"][0] in ("custom", "local_shell"):
                if state["finished"]:
                    raise _bad_stream()
                if typ.endswith(".delta"):
                    delta = event.get("delta")
                    if not isinstance(delta, str) or state["args_final"] is not None:
                        raise _bad_stream()
                    size = len(delta.encode())
                    state["size"] += size
                    self.argument_bytes += size
                    if state["size"] > MAX_ARGUMENT_BYTES or self.argument_bytes > MAX_TOTAL_ARGUMENT_BYTES:
                        raise _bad_stream()
                    state["args"].append(delta)
                    return []
                return self._finish_arguments(state, event.get("arguments"))
            if state is not None and "name" in event:
                event["name"] = state["spec"][2]
                if state["spec"][1] is not None:
                    event["namespace"] = state["spec"][1]
        elif typ == "response.output_item.done":
            item = event.get("item")
            state = self._state(event)
            if state is None and isinstance(item, dict) and item.get("name") in self.specs:
                raise _bad_stream()
            if state is not None:
                if state["finished"] or not isinstance(item, dict) or any(
                        item.get(k) != state["item"].get(k) for k in ("id", "call_id", "name", "type")):
                    raise _bad_stream()
                extra = []
                if state["spec"][0] in ("custom", "local_shell"):
                    extra = self._finish_arguments(state, item.get("arguments"))
                event["item"] = self.restore_item(item)
                state["done_signature"] = _call_signature(event["item"])
                state["finished"] = True
                state["item"].pop("arguments", None)
                return extra + [event]
        if isinstance(event.get("response"), dict):
            event["response"] = self.restore_response(event["response"])
        if typ in ("response.completed", "response.incomplete", "response.failed", "error"):
            if typ == "response.completed":
                if any(not s["finished"] for s in self.calls.values()):
                    raise _bad_stream()
                response = event.get("response")
                if not isinstance(response, dict) or not isinstance(response.get("output"), list):
                    raise _bad_stream()
                seen = set()
                for item in response["output"]:
                    if not isinstance(item, dict):
                        raise _bad_stream()
                    item_id = item.get("id")
                    state = self.calls.get(item_id)
                    if state is not None:
                        if item_id in seen or _call_signature(item) != state.get("done_signature"):
                            raise _bad_stream()
                        seen.add(item_id)
                    elif (item.get("type") in ("custom_tool_call", "local_shell_call") or
                          (item.get("type") == "function_call" and item.get("namespace") is not None)):
                        raise _bad_stream()
                if seen != set(self.calls):
                    raise _bad_stream()
            self.terminal = True
            if typ in ("response.failed", "error"):
                # A failed generation may never finish a shell action. Drop only
                # its un-emitted placeholder, then deliver the terminal error.
                for state in self.calls.values():
                    deferred = state.pop("deferred", None)
                    if deferred is not None:
                        deferred.ready = True
        return [event]

    def _encode(self, event, extra):
        typ = event.get("type")
        if "sequence_number" in event or (isinstance(typ, str) and typ.startswith("response.")):
            event["sequence_number"] = self.sequence
            self.sequence += 1
        lines = list(extra)
        if isinstance(typ, str):
            lines.append("event: " + typ)
        lines.append("data: " + _dumps(event))
        return ("\n".join(lines) + "\n\n").encode()

    def _queue_events(self, events, extra):
        output = []
        for event in events:
            if not self.held and isinstance(event, dict):
                output.append(self._encode(event, extra))
                continue
            # Charge a deferred shell item's maximum size up front, so a client
            # cannot accumulate unbounded later output behind unfinished actions.
            size = MAX_ARGUMENT_BYTES if isinstance(event, _DeferredEvent) else len(_dumps(event).encode())
            self.held_bytes += size
            if self.held_bytes > MAX_EVENT_BYTES:
                raise _bad_stream()
            self.held.append((event, tuple(extra), size))
        while self.held:
            event, metadata, size = self.held[0]
            if isinstance(event, _DeferredEvent):
                if not event.ready:
                    break
                event = event.event
            self.held.popleft()
            self.held_bytes -= size
            if event is not None:
                output.append(self._encode(event, metadata))
        return b"".join(output)

    def _frame(self, raw):
        try:
            text = raw.decode("utf-8")
        except UnicodeError:
            raise _bad_stream() from None
        data, extra = [], []
        for line in text.split("\n"):
            line = line.removesuffix("\r")
            if line.startswith("data:"):
                data.append(line[5:].removeprefix(" "))
            elif line == "data":
                data.append("")
            elif not line.startswith("event:"):
                extra.append(line)
        if not data:
            return raw + b"\n\n"
        payload = "\n".join(data)
        if payload == "[DONE]":
            if not self.terminal or self.held:
                raise _bad_stream()
            return b"data: [DONE]\n\n"
        try:
            event = json.loads(payload)
        except ValueError:
            raise _bad_stream() from None
        if not isinstance(event, dict):
            raise _bad_stream()
        return self._queue_events(self._translate_event(event), extra)

    def feed_sse(self, chunk, final=False):
        if self.closed or not isinstance(chunk, bytes):
            raise _bad_stream()
        self.pending.extend(chunk)
        out = []
        while True:
            match = _FRAME_END.search(self.pending)
            if match is None:
                break
            if match.start() > MAX_EVENT_BYTES:
                raise _bad_stream()
            frame = bytes(self.pending[:match.start()])
            del self.pending[:match.end()]
            if frame:
                out.append(self._frame(frame))
        if len(self.pending) > MAX_EVENT_BYTES:
            raise _bad_stream()
        if final:
            self.closed = True
            if self.pending.strip() or not self.terminal or self.held:
                raise _bad_stream()
            self.pending.clear()
        return b"".join(out)


def _convert_tool(adapter, tool, namespace=None, namespace_description=None):
    if not isinstance(tool, dict):
        raise CompatError("Each tool must be an object.", code="invalid_value")
    kind = tool.get("type")
    if kind == "namespace" and namespace is None:
        _check_fields(tool, {"type", "name", "description", "tools"})
        ns = _name(tool.get("name"))
        if not isinstance(tool.get("tools"), list) or not tool["tools"]:
            raise CompatError("A namespace must contain a nonempty tools list.", code="invalid_value")
        if "description" in tool and not isinstance(tool["description"], str):
            raise CompatError("Namespace description must be a string.", code="invalid_value")
        result = []
        for child in tool["tools"]:
            if not isinstance(child, dict) or child.get("type") not in ("function", "custom"):
                raise _unsupported()
            result.extend(_convert_tool(adapter, child, ns, tool.get("description")))
        return result
    if kind == "function":
        _check_fields(tool, {"type", "name", "description", "parameters", "strict"})
        if namespace is None:
            name = _name(tool.get("name"))
            if name in adapter.plain_names:
                raise CompatError("Duplicate tool definitions are not supported.", code="invalid_value")
            adapter.plain_names.add(name)
            if name in adapter.specs:
                raise CompatError("Tool names conflict with the compatibility namespace.", code="invalid_value")
            return [copy.deepcopy(tool)]
        result = copy.deepcopy(tool)
    elif kind == "custom":
        _check_fields(tool, {"type", "name", "description", "format"})
        try:
            validator = prepare_format(tool.get("format"))
        except GrammarError:
            raise _unsupported() from None
        result = {"type": "function", "parameters": {
            "type": "object", "properties": {"input": {"type": "string"}},
            "required": ["input"], "additionalProperties": False}, "strict": True}
    elif kind == "local_shell" and namespace is None:
        _check_fields(tool, {"type"})
        result = {"type": "function", "parameters": copy.deepcopy(_SHELL_PARAMETERS), "strict": False}
    else:
        raise _unsupported()
    name = "local_shell" if kind == "local_shell" else _name(tool.get("name"))
    result["name"] = adapter.register(kind, namespace, name, active=True)
    if kind == "custom" and validator is not None:
        adapter.validators[result["name"]] = validator
    description = tool.get("description", "")
    if not isinstance(description, str):
        raise CompatError("Tool description must be a string.", code="invalid_value")
    prefix = ("Tool " + (namespace + "." if namespace else "") + name + ".")
    if namespace_description:
        prefix += " Namespace description: " + namespace_description
    if kind == "custom":
        prefix += " Return the exact raw text for this custom tool in the input string."
        if validator is not None:
            prefix += (" The text must follow this apply_patch grammar. Invalid text will be rejected "
                       "before it is delivered to the client:\n" + tool["format"]["definition"])
    elif kind == "local_shell":
        prefix += " Request a shell exec action. The client executes it and returns the result."
    result["description"] = prefix + ("\n" + description if description else "")
    return [result]


def _convert_input(adapter, item):
    if not isinstance(item, dict):
        return copy.deepcopy(item)
    typ = item.get("type")
    result = copy.deepcopy(item)
    if typ in ("function_call", "custom_tool_call", "local_shell_call"):
        namespace = item.get("namespace")
        if typ == "function_call" and namespace is None:
            return result
        kind = {"function_call": "function", "custom_tool_call": "custom",
                "local_shell_call": "local_shell"}[typ]
        if kind == "local_shell" and namespace is not None:
            raise _unsupported()
        name = "local_shell" if kind == "local_shell" else item.get("name")
        result["type"] = "function_call"
        result["name"] = adapter.register(kind, namespace, name)
        result.pop("namespace", None)
        if kind == "custom":
            if not isinstance(item.get("input"), str):
                raise CompatError("custom_tool_call input must be a string.", "input", "invalid_value")
            result["arguments"] = _dumps({"input": result.pop("input")})
        elif kind == "local_shell":
            _shell_action(item.get("action"), request=True)
            result["arguments"] = _dumps({"action": result.pop("action")})
    elif typ == "custom_tool_call_output":
        result["type"] = "function_call_output"
    elif typ == "local_shell_call_output":
        if not isinstance(item.get("id"), str) or not item["id"] or "call_id" in item:
            raise CompatError("local_shell_call_output requires its call identifier in id.", "input", "invalid_value")
        result["type"] = "function_call_output"
        result["call_id"] = result.pop("id")
    elif typ not in (None, "message", "function_call_output", "reasoning"):
        raise _unsupported()
    return result


def _convert_choice(adapter, choice):
    if isinstance(choice, str) and choice in ("auto", "none", "required"):
        return choice
    if not isinstance(choice, dict):
        raise CompatError("Unsupported tool_choice format.", "tool_choice")
    kind = choice.get("type")
    if kind == "local_shell":
        _check_fields(choice, {"type"})
        candidates = [a for a in adapter.active if adapter.specs[a][0] == "local_shell"]
    elif kind in ("function", "custom"):
        _check_fields(choice, {"type", "name", "namespace"})
        name = _name(choice.get("name"))
        namespace = choice.get("namespace", _MISSING)
        candidates = [a for a in adapter.active
                      if adapter.specs[a][0] == kind and adapter.specs[a][2] == name
                      and (namespace is _MISSING or adapter.specs[a][1] == namespace)]
        if kind == "function" and name in adapter.plain_names and namespace in (_MISSING, None):
            candidates.append(name)
    else:
        raise CompatError("This tool_choice type is not supported.", "tool_choice")
    if len(candidates) != 1:
        raise CompatError("tool_choice must identify exactly one declared tool; specify its namespace "
                          "when names are ambiguous.", "tool_choice", "invalid_value")
    return {"type": "function", "name": candidates[0]}


def prepare(body):
    """Return (adapted body, request-local adapter or None, safe rewrite labels).

    The input is never mutated. Ordinary flat function-only requests keep their
    original object and streaming fast path. Unsupported tools fail even when
    the requested tool_choice is 'none', rather than being silently discarded.
    """
    if not isinstance(body, dict):
        raise CompatError("Responses body must be an object.", None, "invalid_value")
    adapter = ToolAdapter(body)
    result = copy.deepcopy(body)
    labels = set()
    if "tools" in body and body["tools"] is not None:
        if not isinstance(body["tools"], list) or len(body["tools"]) > MAX_TOOLS:
            raise CompatError("tools must be a bounded list.", code="invalid_value")
        converted = []
        for tool in body["tools"]:
            converted.extend(_convert_tool(adapter, tool))
            if tool["type"] != "function":
                labels.add("responses-tools:" + tool["type"])
        if len(converted) > MAX_TOOLS:
            raise CompatError("Too many flattened tools.", code="invalid_value")
        result["tools"] = converted
    if isinstance(body.get("input"), list):
        result["input"] = [_convert_input(adapter, x) for x in body["input"]]
        if result["input"] != body["input"]:
            labels.add("responses-tools:history")
    if "tool_choice" in body and body["tool_choice"] is not None:
        result["tool_choice"] = _convert_choice(adapter, body["tool_choice"])
    if adapter.validators:
        labels.add("responses-tools:apply-patch-grammar")
    if not adapter.specs and result == body:
        return body, None, []
    return result, adapter, sorted(labels)
