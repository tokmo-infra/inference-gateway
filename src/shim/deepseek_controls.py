"""Flash performance defaults and explicit official sampling, Python rollback path."""
from copy import deepcopy
import math

from .shim_protocol import ProtocolError, _same_json

PROFILE = 'performance-default-v1'
MODELS = frozenset(('deepseek-v4.1-flash-1017', 'deepseek-v4.1-flash', 'deepseek-4.1-flash'))
CONTROLS = ('temperature', 'top_p', 'presence_penalty', 'frequency_penalty', 'top_k',
            'min_p', 'repetition_penalty', 'seed', 'thinking', 'reasoning_effort', 'thinking_token_budget')


def _object(body, key):
    value = body.get(key)
    if value is None:
        return {}
    if not isinstance(value, dict):
        raise ProtocolError(key, 'Expected an object or null.')
    return value.copy()


def _effort(value, key):
    if value is None:
        return None
    mapping = {'none': 'none', 'minimal': 'low', 'low': 'low', 'medium': 'high',
               'high': 'high', 'xhigh': 'high', 'max': 'max', 'ultra': 'max'}
    if not isinstance(value, str) or value not in mapping:
        raise ProtocolError(key, 'Unsupported reasoning effort.')
    return mapping[value]


def _number(body, key, low, high, exclusive=False):
    value = body.get(key)
    if value is not None and (type(value) not in (int, float) or not math.isfinite(value)
            or value > high or (value <= low if exclusive else value < low)):
        raise ProtocolError(key, 'Sampling parameter is outside its supported range.')
    return value


def apply(body, endpoint):
    result = deepcopy(body)
    if body.get('model') not in MODELS or endpoint == 'messages/count_tokens':
        return result, []
    if 'chat_template_args' in result:
        alias = result.pop('chat_template_args')
        if 'chat_template_kwargs' in result and not _same_json(result['chat_template_kwargs'], alias):
            raise ProtocolError('chat_template_args', 'Conflicting template argument aliases.')
        result['chat_template_kwargs'] = alias
    body = result
    temperature = _number(body, 'temperature', 0, 2)
    top_p = _number(body, 'top_p', 0, 1, endpoint == 'chat/completions')
    for key in ('presence_penalty', 'frequency_penalty'):
        _number(body, key, -2, 2)
    kwargs = _object(body, 'chat_template_kwargs')
    for key in ('thinking', 'enable_thinking'):
        if kwargs.get(key) is not None and type(kwargs[key]) is not bool:
            raise ProtocolError('chat_template_kwargs.' + key, 'Expected a boolean or null.')
    nested = _effort(kwargs.get('reasoning_effort'), 'chat_template_kwargs.reasoning_effort')
    nested_mode = kwargs.get('thinking_mode')
    if nested_mode is not None and nested_mode not in ('enabled', 'disabled', 'adaptive'):
        raise ProtocolError('chat_template_kwargs.thinking_mode', 'Unsupported thinking mode.')
    container = {'responses': 'reasoning', 'messages': 'output_config'}.get(endpoint)
    config = _object(body, container) if container else {}
    public = _effort(body.get('reasoning_effort'), 'reasoning_effort') if endpoint == 'chat/completions' else _effort(config.get('effort'), container + '.effort')
    thinking = _object(body, 'thinking')
    mode = None
    if body.get('thinking') is not None:
        kind = thinking.get('type')
        if kind in ('enabled', 'disabled') or (endpoint == 'messages' and kind == 'adaptive'):
            mode = kind != 'disabled'
        else:
            raise ProtocolError('thinking.type', 'Unsupported thinking mode.')
    grade = public or nested or 'high'
    if mode is not None:
        enabled = mode
    elif endpoint == 'chat/completions' and 'reasoning_effort' in body and body['reasoning_effort'] is None:
        enabled = False  # Existing Chat null compatibility; explicit mode wins.
    elif public is not None:
        enabled = public != 'none'
    elif kwargs.get('thinking') is not None:
        enabled = kwargs['thinking']
    elif kwargs.get('enable_thinking') is not None:
        enabled = kwargs['enable_thinking']
    elif nested_mode is not None:
        enabled = nested_mode != 'disabled'
    else:
        enabled = grade != 'none'
    explicit = any(k in body for k in CONTROLS) or 'effort' in config or any(
        k in kwargs for k in ('thinking', 'enable_thinking', 'reasoning_effort', 'thinking_mode'))
    if not explicit:
        result.update(temperature=0.0, top_p=1.0)
        return result, ['deepseek-performance-default']
    if grade == 'none':
        grade = 'high'
    if endpoint in ('chat/completions', 'responses'):
        kwargs.pop('thinking_mode', None)
        kwargs.pop('reasoning_effort', None)
        kwargs.update(thinking=enabled, enable_thinking=enabled)
        if enabled:
            kwargs['reasoning_effort'] = grade
        result['chat_template_kwargs'] = kwargs
        result.pop('thinking', None)
        if endpoint == 'chat/completions':
            result.pop('reasoning_effort', None)
            if enabled:
                result['reasoning_effort'] = grade
        else:
            config['effort'] = grade if enabled else 'none'
            result[container] = config
    else:
        thinking.pop('budget_tokens', None)
        thinking['type'] = 'adaptive' if enabled else 'disabled'
        result['thinking'] = thinking
        config.pop('effort', None)
        if enabled:
            config['effort'] = grade
        result[container] = config
        result.pop('top_k', None)
    result['temperature'] = 1.0 if enabled else (1.0 if temperature is None else temperature)
    result['top_p'] = max(.95, 1.0 if top_p is None else top_p) if enabled else 1.0
    if enabled:
        result.pop('presence_penalty', None)
        result.pop('frequency_penalty', None)
    return result, ['deepseek-explicit-official']
