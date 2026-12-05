"""GLM 5.3 official controls, independent of Kimi and DeepSeek policies."""
from .shim_protocol import ProtocolError
from .shim_media_adapter import media_parts

MODELS = frozenset(('glm-5.3', 'glm-5.3-flash'))


def apply(body, endpoint):
    if body['model'] == 'glm-5.3':
        for path, _, _ in media_parts(body, endpoint):
            raise ProtocolError(path, 'GLM-5.3 accepts text input only.')
    if 'stream' in body and type(body['stream']) is not bool:
        raise ProtocolError('stream', 'Expected a boolean.')
    thinking = body.get('thinking', {})
    if not isinstance(thinking, dict):
        raise ProtocolError('thinking', 'Expected an object.')
    allowed = ('enabled', 'adaptive') if endpoint == 'messages' else ('enabled',)
    if 'type' in thinking and thinking['type'] not in allowed:
        raise ProtocolError('thinking.type', 'This model requires thinking to remain enabled.')
    kwargs = body.setdefault('chat_template_kwargs', {})
    if not isinstance(kwargs, dict):
        raise ProtocolError('chat_template_kwargs', 'Expected an object.')
    for key in ('thinking', 'enable_thinking'):
        if key in kwargs and kwargs[key] is not True:
            raise ProtocolError('chat_template_kwargs.' + key, 'This model requires thinking to remain enabled.')
    def effort(value, key):
        if not isinstance(value, str) or value not in ('low', 'high', 'max'):
            raise ProtocolError(key, 'Expected low, high or max.')
        return value
    values = [effort(kwargs[k], 'chat_template_kwargs.' + k) for k in ('reasoning_effort', 'thinking_effort') if k in kwargs]
    if endpoint == 'chat/completions':
        parent, key, path = body, 'reasoning_effort', 'reasoning_effort'
    else:
        name = 'reasoning' if endpoint == 'responses' else 'output_config'
        parent = body.setdefault(name, {})
        if not isinstance(parent, dict):
            raise ProtocolError(name, 'Expected an object.')
        key, path = 'effort', name + '.effort'
    # Older clients send 'none'. GLM 5.3 always thinks; use its lowest native effort.
    legacy_none = parent.get(key) == 'none'
    selected = 'low' if legacy_none else effort(parent[key], path) if key in parent else values[0] if values else 'max'
    if any(v != selected for v in values):
        raise ProtocolError('chat_template_kwargs', 'Conflicting reasoning effort controls.')
    parent[key] = selected
    kwargs.update(enable_thinking=True, reasoning_effort=selected)
    kwargs.pop('thinking_effort', None)
    if 'clear_thinking' in thinking:
        clear = thinking['clear_thinking']
        if type(clear) is not bool:
            raise ProtocolError('thinking.clear_thinking', 'Expected a boolean.')
        if 'clear_thinking' in kwargs and kwargs['clear_thinking'] is not clear:
            raise ProtocolError('thinking.clear_thinking', 'Conflicting clear_thinking controls.')
        kwargs['clear_thinking'] = clear
    messages = body.get('input' if endpoint == 'responses' else 'messages')
    if isinstance(messages, list):
        for message in messages:
            if isinstance(message, dict) and message.get('role') == 'developer':
                message['role'] = 'system'
    return ['glm:official-first', 'glm:effort:none->low'] if legacy_none else ['glm:official-first']
