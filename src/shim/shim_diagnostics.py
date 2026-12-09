"""Local diagnostics hook for the Shim's existing HTTP 400 error builder.

Call diagnose_bad_request after the upstream status is known and before
sending the error. Pass an already decoded JSON body (or None), the selected
endpoint without /v1/, and the Shim's own public correlation ID. Use .param
in an existing param slot and .request_id in the existing correlation
channel. The result is not a response envelope; keep the original status,
protocol-specific envelope and neutral message. None means the status is
outside this hook's scope. Do not call to construct terminal SSE events.

If a generic 400 has no structured location, an optional Verified400Rule
can supply a public parameter and distinguish unsupported from invalid.
Provide rules from reviewed local code/config and set verified_signal only
from an explicit rejection fact or a verified condition tied to the actual
rejection. A generic status, backend prose, or a suspicious request value
does not establish that fact. Use the server-selected binding (including
its policy version when relevant), canonical model, and endpoint; never
pass client-provided markers as evidence. No rules are enabled by default.

Only fixed public field names and bounded array indices leave the hook.
Unknown paths (including free-form keys), unsupported location formats and
conflicting locations are omitted. The hook does not parse raw bodies,
inspect request values, copy backend text or generate request IDs.
"""

from dataclasses import dataclass
from enum import Enum
import re


__all__ = ["BadRequestDiagnostic", "Reason", "Verified400Rule", "diagnose_bad_request"]

_MAX_PATH = 160
_MAX_PARTS = 12
_MAX_INDEX = 999_999
_MAX_DETAILS = 16
_MAX_RULES = 64
_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}")
_FIELD = r"[a-zA-Z_][a-zA-Z0-9_]*"
_INDEX = r"0|[1-9][0-9]{0,5}"
_HEAD = re.compile(_FIELD)
_TAIL = re.compile(rf"\.(?:({_FIELD})|({_INDEX}))|\[({_INDEX})\]")


def _fields(leaves, **branches):
    return {**dict.fromkeys(leaves.split(), {}), **branches}


def _items(node):
    return {"[]": node}


# This is a display allowlist, not a request validator. The leaves of
# arbitrary maps (metadata, tool input, JSON Schema, etc.) are opaque.
_MEDIA_URL = _fields("url detail format")
_MEDIA_SOURCE = _fields("type media_type data url file_id")
_PART = _fields(
    "type text refusal annotations file_id file_data filename detail format id "
    "input is_error tool_use_id name arguments signature thinking",
    image_url=_MEDIA_URL, video_url=_MEDIA_URL, source=_MEDIA_SOURCE,
    input_audio=_fields("data format"),
)
_CONTENT = _items({**_PART, "content": _items(_PART)})
_FUNCTION = _fields("name description parameters strict arguments")
_MESSAGE = _fields(
    "type id role name refusal tool_call_id call_id arguments status",
    content=_CONTENT, function_call=_FUNCTION,
    tool_calls=_items(_fields("id type index", function=_FUNCTION)),
)
_TOOL = _fields("type name description parameters strict input_schema", function=_FUNCTION)
_TOOL_CHOICE = _fields("type name disable_parallel_tool_use", function=_FUNCTION)
_CONTROLS = _fields(
    "model temperature top_p top_k min_p stream stop seed user metadata "
    "frequency_penalty presence_penalty max_tokens parallel_tool_calls",
    tools=_items(_TOOL), tool_choice=_TOOL_CHOICE,
)
_MESSAGES = _fields(
    "system stop_sequences service_tier",
    messages=_items(_MESSAGE),
    thinking=_fields("type budget_tokens"),
    output_config=_fields("effort format"),
)
_SCHEMAS = {
    "chat/completions": {
        **_CONTROLS,
        **_fields(
            "max_completion_tokens n logprobs top_logprobs logit_bias "
            "reasoning_effort store service_tier modalities",
            messages=_items(_MESSAGE),
            response_format=_fields("type", json_schema=_fields("name description strict schema")),
            stream_options=_fields("include_usage"),
            prompt_cache_options=_fields("mode ttl"),
        ),
    },
    "responses": {
        **_CONTROLS,
        **_fields(
            "instructions previous_response_id max_output_tokens max_tool_calls "
            "include truncation store service_tier background conversation",
            input=_items({**_MESSAGE, "output": _items(_PART)}),
            previous_input_messages=_items(_MESSAGE),
            reasoning=_fields("effort summary"),
            text=_fields("verbosity", format=_fields("type name description schema strict")),
            prompt_cache_options=_fields("mode ttl"),
        ),
    },
    "messages": {**_CONTROLS, **_MESSAGES},
    "messages/count_tokens": {**_CONTROLS, **_MESSAGES},
}


class Reason(str, Enum):
    """Static fallback classifications; not protocol error codes or messages."""

    UNSUPPORTED_PARAMETER = "unsupported_parameter"
    INVALID_VALUE = "invalid_value"


@dataclass(frozen=True)
class Verified400Rule:
    """An exact binding/model/endpoint/signal match approved by the caller."""

    binding: str
    model: str
    endpoint: str
    signal: str
    param: str
    reason: Reason


@dataclass(frozen=True)
class BadRequestDiagnostic:
    """Project these fields only where the existing protocol permits them."""

    param: str | None
    request_id: str | None
    reason: Reason | None = None


def _checked_path(parts, schema):
    if not 1 <= len(parts) <= _MAX_PARTS:
        return None
    tokens = []
    for part in parts:
        if type(part) is int and 0 <= part <= _MAX_INDEX and tokens:
            key, token = "[]", f"[{part}]"
        elif (type(part) is str and 1 <= len(part) <= _MAX_PATH
              and _HEAD.fullmatch(part)):
            key, token = part, ("." if tokens else "") + part
        else:
            return None
        schema = schema.get(key)
        if schema is None:
            return None
        tokens.append(token)
    path = "".join(tokens)
    return path if len(path) <= _MAX_PATH else None


def _safe_param(value, schema):
    if type(value) is not str or not 1 <= len(value) <= _MAX_PATH:
        return None
    head = _HEAD.match(value)
    if head is None:
        return None
    parts = [head[0]]
    offset = head.end()
    while offset < len(value):
        match = _TAIL.match(value, offset)
        if match is None or len(parts) == _MAX_PARTS:
            return None
        field, dotted, bracketed = match.groups()
        parts.append(field if field else int(dotted or bracketed))
        offset = match.end()
    # Preserve a safe explicit string's spelling, including dotted indices.
    return value if _checked_path(parts, schema) is not None else None


def _detail_param(details, schema):
    if not 1 <= len(details) <= _MAX_DETAILS:
        return None
    path = None
    for item in details:
        loc = item.get("loc") if type(item) is dict else None
        if type(loc) is not list or not 1 <= len(loc) <= _MAX_PARTS + 1:
            return None
        if type(loc[0]) is str and loc[0] == "body":
            loc = loc[1:]
        candidate = _checked_path(loc, schema)
        if candidate is None or (path is not None and candidate != path):
            return None
        path = candidate
    return path


def diagnose_bad_request(
    status: int,
    upstream_body: object,
    *,
    endpoint: str,
    request_id: str | None,
    binding: str | None = None,
    model: str | None = None,
    verified_signal: str | None = None,
    verified_rules: tuple[Verified400Rule, ...] = (),
) -> BadRequestDiagnostic | None:
    """Prefer safe error.param, then an unambiguous detail[].loc, then a rule.

    Endpoint keys are chat/completions, responses, messages and
    messages/count_tokens. Location arrays may start with the literal body
    marker; integer segments render as [n]. A rejected explicit location
    suppresses fallback. Multiple matching rules also suppress fallback.
    The request ID must be Shim-generated or otherwise trusted by the caller;
    only bounded ASCII IDs with no whitespace are returned.
    """
    if not isinstance(status, int) or status != 400:
        return None
    if type(request_id) is not str or len(request_id) > 128 or not _ID.fullmatch(request_id):
        request_id = None
    unknown = BadRequestDiagnostic(None, request_id)
    schema = _SCHEMAS.get(endpoint) if type(endpoint) is str and len(endpoint) <= 32 else None
    if schema is None:
        return unknown

    body = upstream_body if type(upstream_body) is dict else {}
    error = body.get("error")
    explicit = error.get("param") if type(error) is dict else None
    param = _safe_param(explicit, schema)
    if param is not None:
        return BadRequestDiagnostic(param, request_id)

    details = body.get("detail")
    has_details = (type(details) is list and bool(details)) or (
        type(details) is dict and "loc" in details
    )
    if has_details and type(details) is list:
        param = _detail_param(details, schema)
        if param is not None:
            return BadRequestDiagnostic(param, request_id)
    if explicit is not None or has_details:
        return unknown

    if (not all(type(value) is str and value for value in (binding, model, verified_signal))
            or type(verified_rules) is not tuple or len(verified_rules) > _MAX_RULES):
        return unknown
    match = None
    for rule in verified_rules:
        if type(rule) is Verified400Rule and (rule.binding, rule.model, rule.endpoint, rule.signal) == (
            binding, model, endpoint, verified_signal
        ):
            if match is not None:
                return unknown
            match = rule
    if match is not None and type(match.reason) is Reason:
        param = _safe_param(match.param, schema)
        if param is not None:
            return BadRequestDiagnostic(param, request_id, match.reason)
    return unknown
