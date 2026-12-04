"""Pure request normalization for use behind the parent Shim's binding gates.

Inputs are decoded JSON objects. Results are new top-level dicts with copies of
any changed containers; untouched subtrees are shared. Neither adapter validates
an entire request or establishes parity with a live upstream.
"""

__all__ = ["ProtocolError", "adapt_responses", "adapt_ds_sampling"]


class ProtocolError(ValueError):
    """A compatibility error with a safe message and a public field path."""

    status = 400
    code = "invalid_value"

    def __init__(self, param: str | None, message: str):
        super().__init__(message)
        self.param = param
        self.message = message
        self.error = {"error": {"type": "invalid_request_error", "code": self.code,
                                "param": param, "message": message}}


def _copy_body(body: dict) -> dict:
    if not isinstance(body, dict):
        raise ProtocolError(None, "Request body must be an object.")
    return body.copy()


def _same_json(left, right) -> bool:
    # Python's equality conflates booleans, integers and floats even inside a
    # schema. The Router compares the parsed JSON values without that coercion.
    if type(left) is not type(right):
        return False
    if isinstance(left, dict):
        return left.keys() == right.keys() and all(
            _same_json(value, right[key]) for key, value in left.items()
        )
    if isinstance(left, list):
        return len(left) == len(right) and all(
            _same_json(a, b) for a, b in zip(left, right)
        )
    return left == right


def _unwrap_function(value, path: str):
    if not (isinstance(value, dict) and value.get("type") == "function"
            and "function" in value):
        return value
    wrapped = value["function"]
    if not isinstance(wrapped, dict):
        raise ProtocolError(f"{path}.function", "Expected a function object.")
    result = value.copy()
    del result["function"]
    for key in sorted(wrapped):
        nested = wrapped[key]
        if key == "function":
            raise ProtocolError(f"{path}.function", "Unexpected second function wrapper.")
        if key in result and not _same_json(result[key], nested):
            raise ProtocolError(f"{path}.{key}",
                                "Conflicting nested and top-level function fields.")
        result.setdefault(key, nested)
    return result


def _assistant_item(item):
    if isinstance(item, dict) and "type" not in item and item.get("role") == "assistant":
        parts = item.get("content")
        if isinstance(parts, list) and parts and all(
            isinstance(part, dict) and part.get("type") in ("output_text", "refusal")
            for part in parts
        ):
            return {**item, "type": "message"}
    return item


def adapt_responses(body: dict) -> dict:
    """Apply Router 1f02debe's ingress rules before prepare_response_tools.

    Named choices stay named. Only wrapper errors are diagnosed here; other
    validation and tool policies belong to the caller or upstream.
    """
    result = _copy_body(body)
    if isinstance(body.get("tools"), list):
        result["tools"] = [_unwrap_function(tool, f"tools[{i}]")
                           for i, tool in enumerate(body["tools"])]
    if "tool_choice" in body:
        result["tool_choice"] = _unwrap_function(body["tool_choice"], "tool_choice")
    if isinstance(body.get("input"), list):
        result["input"] = [_assistant_item(item) for item in body["input"]]
    return result


_CHAT = "/v1/chat/completions"
_RESPONSES = "/v1/responses"
_MESSAGES = "/v1/messages"
_DS41 = ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash", "deepseek-4.1-flash")
_OPENAI_EFFORTS = ("none", "minimal", "low", "medium", "high", "xhigh", "max")
_MESSAGES_EFFORTS = ("none", "low", "medium", "high", "xhigh", "max")


def _optional_object(body: dict, key: str) -> dict | None:
    value = body.get(key)
    if value is None:
        return {}
    return value if isinstance(value, dict) else None


def _valid_effort(effort, allowed: tuple) -> bool:
    return effort is None or (isinstance(effort, str) and effort in allowed)


def _valid_temperature(value, maximum: float) -> bool:
    # The ordered range check also rejects non-finite floats, without coercing
    # booleans, numeric strings or arbitrarily large JSON integers.
    return value is None or (type(value) in (int, float) and 0 <= value <= maximum)


def _template_thinking(kwargs: dict, effort: str | None) -> bool:
    # b41a888d: explicit endpoint effort, then template effort. The flags are
    # ORed; absent/null enable_thinking uses the Router's implicit default.
    effort = effort if effort is not None else kwargs.get("reasoning_effort")
    if effort == "none":
        return False
    thinking, enabled = kwargs.get("thinking"), kwargs.get("enable_thinking")
    if enabled is None:
        enabled = effort is not None or thinking is None
    return thinking is True or enabled is True


def _public_chat(body: dict, result: dict, kwargs: dict) -> bool | None:
    effort, thinking = body.get("reasoning_effort"), body.get("thinking")
    # The public Shim stringified a present effort: null and any casing of
    # "none" both selected its off path. An omitted effort did not.
    none_effort = "reasoning_effort" in body and (
        effort is None or (isinstance(effort, str) and effort.lower() == "none")
    )
    if not none_effort and not _valid_effort(effort, _OPENAI_EFFORTS):
        return None
    if thinking is not None and not (
        isinstance(thinking, dict) and set(thinking) == {"type"}
        and thinking["type"] in ("enabled", "disabled")
    ):
        return None

    # The documented public toggle wins over effort and template aliases.
    # Resolve it here once: forwarding effort="none" alongside enabled=True
    # lets an engine renderer disable thinking again despite the public mode.
    if thinking is not None:
        enabled = thinking["type"] == "enabled"
        result.pop("thinking")
        kwargs = {**kwargs, "thinking": enabled, "enable_thinking": enabled}
        if not enabled or kwargs.get("reasoning_effort") == "none":
            kwargs.pop("reasoning_effort", None)
        result["chat_template_kwargs"] = kwargs
        if not enabled or none_effort:
            result.pop("reasoning_effort", None)
        if "top_p" not in body:
            result["top_p"] = 0.95
        if "temperature" not in body:
            result["temperature"] = 1.0
        return enabled

    # Retain existing compatibility for requests without an explicit toggle.
    if (none_effort and "chat_template_kwargs" in body
            and body["chat_template_kwargs"] is None):
        # The old Shim's attempt to set a flag on null caused it to forward
        # the original body. The Router then used its native precedence.
        return effort is None
    if none_effort:
        kwargs = {**kwargs, "enable_thinking": False}
        result["chat_template_kwargs"] = kwargs
        result.pop("reasoning_effort", None)
        effort = None
    if "top_p" not in body:
        result["top_p"] = 0.95
    if "temperature" not in body:
        result["temperature"] = 1.0

    if effort is not None:
        return True
    flag = kwargs.get("thinking")
    if flag is None:
        flag = kwargs.get("enable_thinking")
    return flag is not False and kwargs.get("reasoning_effort") != "none"


def _messages(body: dict, result: dict, kwargs: dict) -> bool | None:
    config = _optional_object(body, "output_config")
    thinking = _optional_object(body, "thinking")
    if config is None or thinking is None:
        return None
    effort = config.get("effort")
    if not _valid_effort(effort, _MESSAGES_EFFORTS):
        return None
    mode = thinking.get("type")
    if body.get("thinking") is not None:
        if mode not in ("enabled", "disabled", "adaptive"):
            return None
        if mode == "enabled":
            budget = thinking.get("budget_tokens")
            max_tokens = body.get("max_tokens")
            if (type(budget) is not int or budget < 1024
                    or (type(max_tokens) is int and budget >= max_tokens)):
                return None
        if thinking.get("display") not in (None, "summarized", "omitted", "updates"):
            return None

    # b41a888d removes only this compatibility spelling: an explicit thinking
    # object survives, including adaptive, and then the template decides.
    if effort == "none":
        result["output_config"] = {k: v for k, v in config.items() if k != "effort"}
        effort = None
        if body.get("thinking") is None:
            result["thinking"] = {"type": "disabled"}
            mode = "disabled"
    return mode != "disabled" and _template_thinking(kwargs, effort)


def adapt_ds_sampling(body: dict, endpoint: str) -> dict:
    """Return public-path DS4.1 Flash controls for an opted-in binding.

    Takes a canonical /v1 endpoint path. Other paths and models pass through;
    bind/resolve the model before calling (no ambient model default is read).
    Malformed sampling or thinking fields known here are not repaired or
    coerced. Unrelated validation, actual defaults and generation stay upstream.
    """
    result = _copy_body(body)
    model = body.get("model")
    if (endpoint not in (_CHAT, _RESPONSES, _MESSAGES) or not isinstance(model, str)
            or model.lower() not in _DS41):
        return result

    # b41a888d accepted temperatures through 2 on its direct Messages route.
    # Preserve values exceeding the documented public Messages range for validation.
    limit = 1.0 if endpoint == _MESSAGES else 2.0
    if not _valid_temperature(body.get("temperature"), limit):
        return result
    kwargs = _optional_object(body, "chat_template_kwargs")
    if kwargs is None or any(
        kwargs.get(key) is not None and type(kwargs[key]) is not bool
        for key in ("thinking", "enable_thinking")
    ) or not _valid_effort(kwargs.get("reasoning_effort"), _OPENAI_EFFORTS):
        return result

    if endpoint == _CHAT:
        thinking = _public_chat(body, result, kwargs)
    elif endpoint == _RESPONSES:
        reasoning = _optional_object(body, "reasoning")
        if reasoning is None or not _valid_effort(reasoning.get("effort"), _OPENAI_EFFORTS):
            return result
        thinking = _template_thinking(kwargs, reasoning.get("effort"))
    else:
        thinking = _messages(body, result, kwargs)
    if thinking is True:
        result["temperature"] = 1.0
    return result
