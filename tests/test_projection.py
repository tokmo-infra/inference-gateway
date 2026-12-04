import pytest

from shim.shim_projection import BackendProtocolError, SSEProjection, encode_event
from test_dynamo_http import events

USAGE = {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12,
         "prompt_tokens_details": {"cached_tokens": 0}}


@pytest.mark.parametrize("deepseek", (False, True))
@pytest.mark.parametrize("include", (False, True))
def test_fragmented_unicode_multi_choice_usage_is_emitted_once(deepseek, include):
    projector = SSEProjection("chat/completions", deepseek=deepseek, include_usage=include)
    frames = [{"choices": [{"index": 0, "delta": {"content": "中文"}, "finish_reason": None}]},
              *[{"choices": [{"index": i, "delta": {}, "finish_reason": "stop"}]} for i in (0, 1)],
              {"choices": [], "usage": USAGE}]
    wire = b"".join(encode_event("", f) for f in [*frames, "[DONE]"]).replace(b"\n", b"\r\n")
    raw = b"".join(projector.feed(bytes([b])) for b in wire) + projector.feed(b"", final=True)
    output = events(raw.decode())
    measured = [e for e in output if isinstance(e.get("usage"), dict)]
    assert len(measured) == (1 if deepseek or include else 0)
    if measured:
        assert measured[0]["usage"]["prompt_tokens_details"]["cached_tokens"] == 0
        assert bool(measured[0]["choices"]) is deepseek
    assert output[0]["choices"][0]["delta"]["content"] == "中文"


@pytest.mark.parametrize("invalid", (None, -1, True, 11))
def test_invalid_cache_cannot_emit_success(invalid):
    projector = SSEProjection("chat/completions", deepseek=True)
    wire = encode_event("", {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
    wire += encode_event("", {"choices": [], "usage": {**USAGE, "prompt_tokens_details": {"cached_tokens": invalid}}})
    assert projector.feed(wire) == b""
    with pytest.raises(BackendProtocolError):
        projector.feed(encode_event("", "[DONE]"), final=True)


def test_messages_wait_for_actual_usage_without_fabricating_zero():
    projector = SSEProjection("messages")
    assert projector.feed(encode_event("message_start", {"type": "message_start", "message": {"usage": None}})) == b""
    raw = projector.feed(encode_event("content_block_delta", {"type": "content_block_delta",
        "delta": {"type": "text_delta", "text": "OK"}, "usage": {
            "input_tokens": 7, "output_tokens": 2, "cache_read_input_tokens": 3,
            "cache_creation_input_tokens": None, "total_tokens": 12}}))
    values = events(raw.decode())
    assert values[0]["message"]["usage"] == {"input_tokens": 7, "output_tokens": 2, "cache_read_input_tokens": 3}
    assert "usage" not in values[1]
    with pytest.raises(BackendProtocolError):
        projector.feed(b"", final=True)
