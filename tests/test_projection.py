import pytest

from shim.shim_projection import BackendProtocolError, NativeSSEGuard, SSEProjection, encode_event, project_response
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


@pytest.mark.parametrize('deepseek', (False, True))
def test_messages_automatic_cache_billing_category(deepseek):
    usage = {'input_tokens': 7, 'output_tokens': 2, 'cache_read_input_tokens': 3}
    expected = {**usage, 'cache_creation_input_tokens': 0} if deepseek else usage
    assert project_response({'usage': usage}, 'messages', deepseek)['usage'] == expected
    projector = SSEProjection('messages', deepseek=deepseek)
    frames = [{'type': 'message_start', 'message': {'usage': usage}},
              {'type': 'message_delta', 'delta': {'stop_reason': 'end_turn'}, 'usage': usage},
              {'type': 'message_stop'}]
    output = events(projector.feed(b''.join(encode_event(f['type'], f) for f in frames), final=True).decode())
    assert output[0]['message']['usage'] == output[1]['usage'] == expected
    if deepseek:
        assert output[0]['message']['stop_sequence'] is None
        assert output[1]['delta']['stop_sequence'] is None
    assert usage == {'input_tokens': 7, 'output_tokens': 2, 'cache_read_input_tokens': 3}


def test_messages_does_not_invent_matched_stop_sequence():
    usage = {'input_tokens': 7, 'output_tokens': 2, 'cache_read_input_tokens': 3}
    with pytest.raises(BackendProtocolError, match='missing matched stop sequence'):
        project_response({'usage': usage, 'stop_reason': 'stop_sequence'}, 'messages', True)
    projector = SSEProjection('messages', deepseek=True)
    projector.feed(encode_event('message_start', {'type': 'message_start', 'message': {'usage': usage}}))
    with pytest.raises(BackendProtocolError, match='missing matched stop sequence'):
        projector.feed(encode_event('message_delta', {'type': 'message_delta', 'delta': {'stop_reason': 'stop_sequence'}}))


@pytest.mark.parametrize('include_usage', (False, True))
def test_native_chat_keeps_optional_usage_and_incremental_multiple_choices(include_usage):
    guard = NativeSSEGuard('chat/completions')
    first = {'choices': [{'index': 0, 'delta': {'content': '中文'}, 'finish_reason': None},
                         {'index': 1, 'delta': {'content': 'other'}, 'finish_reason': None}]}
    raw = encode_event('', first).replace(b'\n', b'\r\n')
    # A completed event is visible before any finish or usage event, even when
    # UTF-8 and CRLF are split across transport chunks.
    live = b''.join(guard.feed(bytes([byte])) for byte in raw)
    assert events(live.decode()) == [first]
    frames = [{'choices': [{'index': i, 'delta': {}, 'finish_reason': 'length'}]} for i in (0, 1)]
    if include_usage:
        frames.append({'choices': [], 'usage': USAGE})
    raw = b''.join(encode_event('', frame) for frame in [*frames, '[DONE]'])
    out = guard.feed(raw, final=True).decode()
    assert events(out) == frames
    assert out.endswith('data: [DONE]\n\n')


def test_native_messages_keep_start_and_delta_usage_separate():
    frames = [{'type': 'message_start', 'message': {'usage': {'input_tokens': 25, 'output_tokens': 0}}},
              {'type': 'content_block_delta', 'delta': {'type': 'text_delta', 'text': '中文'}},
              {'type': 'message_delta', 'delta': {'stop_reason': 'max_tokens'}, 'usage': {'output_tokens': 2}},
              {'type': 'message_stop'}]
    guard = NativeSSEGuard('messages')
    raw = b''.join(encode_event(frame['type'], frame) for frame in frames)
    assert events(guard.feed(raw, final=True).decode()) == frames


def test_native_responses_incomplete_preserves_nested_payloads():
    frame = {'type': 'response.incomplete', 'response': {'status': 'incomplete', 'created_at': 1.25,
             'incomplete_details': {'reason': 'max_output_tokens'},
             'output': [{'type': 'function_call', 'arguments': '{"created_at":2.5,"temperature":0.2}'}]}}
    guard = NativeSSEGuard('responses')
    value = events(guard.feed(encode_event(frame['type'], frame), final=True).decode())[0]
    assert value['response']['created_at'] == 1
    assert value['response']['output'] == frame['response']['output']
    assert value['response']['incomplete_details'] == frame['response']['incomplete_details']
    assert 'usage' not in value['response']


def test_native_sse_keeps_heartbeats_and_resume_metadata():
    guard = NativeSSEGuard('responses')
    assert guard.feed(b': keepalive\r\n\r\n') == b': keepalive\n\n'
    frame = {'type': 'response.completed', 'response': {'status': 'completed'}}
    raw = b'id: event-17\nretry: 500\n' + encode_event(frame['type'], frame)
    out = guard.feed(raw, final=True)
    assert out.startswith(b'id: event-17\nretry: 500\n')
    assert events(out.decode()) == [frame]
