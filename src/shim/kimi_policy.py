"""K31 public policy: published Kimi API first, production fallback second.

Sources and deliberate changes are recorded in docs/k31-alignment-20261204.md.
This module owns public validation, never model rendering or token accounting.
"""
from .shim_protocol import ProtocolError

MODEL = 'kimi-k3.1-pro'
# The vendor says 100M without a byte definition. Use decimal MB explicitly.
MAX_BODY_BYTES = 150_000_000  # 100 MiB video + Base64 expansion and JSON overhead
IDLE_TIMEOUT = 900.0
EFFORTS = ('none', 'low', 'high', 'max')
IMAGE_DETAILS = ('auto', 'low', 'high', 'original')


def apply(body, endpoint, stream_usage):
    rewrites = []
    allowed = endpoint == 'chat/completions' and normalize_allowed_tools(body)
    if endpoint == 'chat/completions' and normalize_partial(body):
        rewrites.append('partial->continue_final_message')
    if allowed:
        rewrites.append('tool_choice:allowed_tools->subset')
    if 'stream' in body and type(body['stream']) is not bool:
        raise ProtocolError('stream', 'Expected a boolean.')
    stop_key = {'chat/completions': 'stop', 'messages': 'stop_sequences'}.get(endpoint)
    if stop_key is not None and stop_key in body and not (endpoint == 'chat/completions' and body[stop_key] is None):
        value = body[stop_key]
        values = [value] if endpoint == 'chat/completions' and isinstance(value, str) else value
        if not isinstance(values, list):
            raise ProtocolError(stop_key, 'Expected an array of stop strings.')
        if len(values) > 5:
            raise ProtocolError(stop_key, 'At most 5 stop strings are allowed.')
        for value in values:
            if not isinstance(value, str):
                raise ProtocolError(stop_key, 'Expected stop strings.')
            try:
                size = len(value.encode('utf-8'))
            except UnicodeEncodeError:
                raise ProtocolError(stop_key, 'Expected valid UTF-8 stop strings.') from None
            if size > 32:
                raise ProtocolError(stop_key, 'Each stop string must be at most 32 UTF-8 bytes.')
    fixed = {'temperature': 1.0, 'top_p': .95}
    if endpoint in ('chat/completions', 'responses'):
        fixed.update(frequency_penalty=0, presence_penalty=0)
    if endpoint == 'chat/completions':
        fixed['n'] = 1
    for key, value in fixed.items():
        if endpoint == 'responses' and key == 'top_p' and type(body.get(key)) in (int, float) and body[key] == 0:
            continue
        if key in body and (type(body[key]) not in (int, float) or body[key] != value):
            # Preserve deployed fixed-parameter compatibility. Omitted fields
            # stay absent, and diagnostics never contain the caller's value.
            body[key] = value
            rewrites.append(f'force_sampling:{key}={value}')
    thinking = body.get('thinking')
    messages_thinking = endpoint == 'messages' and (
        thinking == {'type':'disabled'} or isinstance(thinking, dict) and (
            thinking.get('type') == 'adaptive' or thinking.get('type') == 'enabled'
            and type(thinking.get('budget_tokens')) is int and thinking['budget_tokens'] >= 1024))
    if 'thinking' in body and not messages_thinking:
        raise ProtocolError('thinking', 'This model always reasons; use reasoning effort low, high or max.')
    kwargs = body.get('chat_template_kwargs')
    template_effort = None
    if isinstance(kwargs, dict):
        for key in ('thinking', 'enable_thinking'):
            if key in kwargs and kwargs[key] is not True:
                raise ProtocolError('chat_template_kwargs.' + key, 'This model requires reasoning to remain enabled.')
        # Retain the deployed template spelling as an ingress extension, but
        # resolve it once here. An engine-only override must not bypass the
        # public enum or disagree with the effective public control.
        for key in ('reasoning_effort', 'thinking_effort'):
            if key not in kwargs:
                continue
            if kwargs[key] not in EFFORTS or kwargs[key] == 'none':
                raise ProtocolError('chat_template_kwargs.' + key, 'Expected low, high or max.')
            if template_effort is not None and kwargs[key] != template_effort:
                raise ProtocolError('chat_template_kwargs.' + key, 'Conflicting reasoning effort controls.')
            template_effort = kwargs[key]

    if endpoint == 'chat/completions':
        # No Chat developer rule is published. Preserve the deployed role
        # adapter; the model encoder accepts system, including dynamic tools.
        for message in body.get('messages') or []:
            if isinstance(message, dict) and message.get('role') == 'developer':
                message['role'] = 'system'
                rewrites.append('developer->system')
        parent, key = body, 'reasoning_effort'
    else:
        name = 'reasoning' if endpoint == 'responses' else 'output_config'
        parent = body.get(name, {})
        if not isinstance(parent, dict):
            raise ProtocolError(name, 'Expected an object.')
        key = 'effort'
        body[name] = parent
    effort = parent.get(key, template_effort or 'max')
    if not isinstance(effort, str) or effort not in EFFORTS or (endpoint == 'messages' and effort == 'none'):
        raise ProtocolError('reasoning_effort' if endpoint == 'chat/completions' else name + '.effort',
                            'Expected low, high or max.')
    if template_effort is not None and effort != template_effort:
        raise ProtocolError('chat_template_kwargs', 'Conflicting public and template reasoning effort controls.')
    # Explicit default prevents an older engine/SDK from selecting a different
    # effort. Actual prompt construction stays in the engine.
    if key not in parent:
        parent[key] = effort
        rewrites.append('effort:template->public' if template_effort is not None else 'effort:default->max')
    if isinstance(kwargs, dict):
        for key in ('thinking', 'enable_thinking', 'reasoning_effort', 'thinking_effort'):
            kwargs.pop(key, None)
        if not kwargs:
            body.pop('chat_template_kwargs', None)

    if 'tool_choice' in body:
        choice = body['tool_choice']
        if endpoint == 'messages':
            valid = (isinstance(choice, dict) and choice.get('type') in ('auto', 'any', 'none')
                     and 'name' not in choice)
        else:
            valid = isinstance(choice, str) and choice in (
                ('auto',) if endpoint == 'responses' else ('auto', 'none', 'required'))
        if not valid:
            raise ProtocolError('tool_choice', 'This tool choice is not supported by this model and endpoint.')
    if endpoint == 'responses':
        body.setdefault('stream', False)
    if endpoint == 'chat/completions' and body.get('stream') is True and stream_usage is not None:
        opts = body.get('stream_options')
        if opts is None and 'stream_options' not in body:
            body['stream_options'] = {'include_usage': stream_usage}
        elif isinstance(opts, dict) and 'include_usage' not in opts:
            opts['include_usage'] = stream_usage
    return rewrites


def normalize_partial(body):
    messages = body.get('messages')
    if not isinstance(messages, list):
        return False
    partial = False
    for index, message in enumerate(messages):
        if not isinstance(message, dict) or 'partial' not in message:
            continue
        flag = message['partial']
        if type(flag) is not bool:
            raise ProtocolError(f'messages.{index}.partial', 'Expected a boolean.')
        if not flag:
            continue
        if index != len(messages)-1 or message.get('role') != 'assistant' or message.get('tool_calls'):
            raise ProtocolError(f'messages.{index}.partial', 'Partial requires a final assistant text message without tool calls.')
        content = message.get('content')
        if isinstance(content, list):
            if any(not isinstance(p, dict) or p.get('type') != 'text' or not isinstance(p.get('text'), str) for p in content):
                raise ProtocolError(f'messages.{index}.content', 'Partial requires text content.')
            content = ''.join(p['text'] for p in content)
            message['content'] = content
        if not isinstance(content, str):
            raise ProtocolError(f'messages.{index}.content', 'Partial requires text content.')
        partial = True
    if not partial:
        return False
    if body.get('tool_choice', 'auto') not in ('auto', 'none'):
        raise ProtocolError('tool_choice', 'Partial text continuation cannot require a tool call.')
    body.update(continue_final_message=True, add_generation_prompt=False, echo=False)
    if body.get('tools') or any(isinstance(m, dict) and 'tools' in m for m in messages):
        body['tool_choice'] = 'none'
    return True


def normalize_allowed_tools(body):
    choice = body.get('tool_choice')
    if not isinstance(choice, dict) or choice.get('type') != 'allowed_tools':
        return False
    def invalid():
        return ProtocolError('tool_choice.allowed_tools',
            'Expected auto or required and a nonempty list of uniquely declared function tools.')
    allowed = choice.get('allowed_tools')
    if not isinstance(allowed, dict) or allowed.get('mode') not in ('auto', 'required'):
        raise invalid()
    selectors, declared = allowed.get('tools'), body.get('tools')
    if not isinstance(selectors, list) or not 1 <= len(selectors) <= 128 or not isinstance(declared, list):
        raise invalid()
    def name(tool):
        if isinstance(tool, dict) and tool.get('type') == 'function' and isinstance(tool.get('function'), dict):
            value = tool['function'].get('name')
            return value if isinstance(value, str) and value else None
    names = set()
    for selector in selectors:
        key = name(selector)
        if key is None or key in names or sum(name(tool) == key for tool in declared) != 1:
            raise invalid()
        names.add(key)
    body['tools'] = [tool for tool in declared if name(tool) in names]
    body['tool_choice'] = allowed['mode']
    return True


def image_detail(part, path):
    # The object spelling is an existing ingress compatibility extension. Its
    # nested detail was not forwarded in production; only top-level detail has
    # a published meaning. Do not inspect arbitrary nested tool arguments.
    value = part.get('image_url')
    if isinstance(value, dict) and isinstance(value.get('url'), str):
        part['image_url'] = value['url']
    if 'detail' in part and part['detail'] not in IMAGE_DETAILS:
        raise ProtocolError(path + '.detail', 'Expected auto, low, high or original.')
    part.setdefault('detail', 'auto')
