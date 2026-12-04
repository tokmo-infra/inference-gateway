"""Request preparation for the pinned Router and Dynamo HTTP contracts.

Call before existing Shim tool validation. The caller still owns auth, history,
deadline, transport and the public response envelope.
"""

from copy import deepcopy
from dataclasses import dataclass
from typing import Literal

from .shim_binding import BindingConfig, BoundRequest, _opaque_id, bind_request
from .shim_diagnostics import diagnose_bad_request
from .shim_media_adapter import IMAGE_OR_VIDEO, ShimMediaError, media_parts
from .shim_protocol import ProtocolError, adapt_ds_sampling, adapt_responses


ROUTER_REVISION = '1054492d5a27e7df3e93e67d1cbc8c190cc89714'
DYNAMO_REVISION = 'a9c2e2270f67363117a3ab1ac42b77e1cd881752'
_GENERATE = frozenset(('chat/completions', 'responses', 'messages'))
_COUNTS = frozenset(('messages/count_tokens',))
_NATIVE_AGENT_HEADERS = frozenset((
    'x-claude-code-session-id', 'x-claude-code-agent-id', 'x-claude-code-parent-agent-id',
    'thread-id', 'x-codex-parent-thread-id', 'x-session-id', 'x-parent-session-id',
))


@dataclass(frozen=True, slots=True)
class BackendPolicy:
    binding: BindingConfig
    target: Literal['legacy', 'router-contract', 'dynamo-contract']
    endpoints: frozenset[str]
    media_owner: Literal['backend', 'worker'] = 'backend'
    router_media_disabled: bool = False
    responses_history: Literal['backend', 'shim', 'stateless'] = 'backend'
    measured_usage: bool = False
    kimi_default_stream_usage: bool | None = None
    dynamo_chat_video: bool = False

    @property
    def backend_revision(self):
        return {'router-contract': ROUTER_REVISION, 'dynamo-contract': DYNAMO_REVISION}.get(self.target)

    def __post_init__(self):
        dynamo = self.target == 'dynamo-contract'
        if self.target not in ('legacy', 'router-contract', 'dynamo-contract'):
            raise ValueError('unknown backend target')
        if (self.binding.binding.backend == 'dynamo') != dynamo:
            raise ValueError('backend target and binding do not match')
        if not self.endpoints or not self.endpoints <= (_GENERATE | (frozenset() if dynamo else _COUNTS)):
            raise ValueError('unsupported endpoint for this target')
        if self.media_owner not in ('backend', 'worker') or self.responses_history not in ('backend', 'shim', 'stateless'):
            raise ValueError('unknown owner')
        if self.media_owner == 'worker' and (self.target == 'legacy' or (
                self.target == 'router-contract' and not self.router_media_disabled)):
            raise ValueError('worker ownership requires a binding with Router conversion disabled')
        if self.media_owner == 'worker' and self.binding.hmac_key is None:
            raise ValueError('worker ownership requires a shared media scope HMAC key')
        if self.measured_usage and not dynamo:
            raise ValueError('measured usage is a Dynamo wire setting')
        if dynamo and 'responses' in self.endpoints and self.responses_history != 'shim':
            raise ValueError('Dynamo Responses requires Shim-owned authorized history')
        if self.dynamo_chat_video and (not dynamo or 'chat/completions' not in self.endpoints):
            raise ValueError('Dynamo video requires a verified Chat binding')


@dataclass(frozen=True, slots=True)
class PreparedRequest:
    body: dict
    bound: BoundRequest
    endpoint: str
    media_rewrites: tuple[str, ...]


def early_responses(body, endpoint, target):
    """Canonicalize before existing prepare_response_tools; safe to invoke twice."""
    if endpoint == 'responses' and (target != 'legacy' or body.get('model') == 'kimi-k3.1-pro'):
        return adapt_responses(body)
    return body


def _adapt_kimi(body, endpoint, stream_usage):
    # compat-v1 freezes the public 2026-12-04 Shim policy, including its
    # endpoint-specific effort aliases. Do not move this into shared routing.
    effort_map = {'none': 'low', 'minimal': 'low', 'low': 'low', 'medium': 'high',
                  'high': 'high', 'xhigh': 'max', 'max': 'max'}
    if endpoint == 'chat/completions':
        thinking = body.get('thinking')
        if isinstance(thinking, dict):
            kwargs = body.get('chat_template_kwargs', {})
            if thinking.get('type') != 'disabled' or isinstance(kwargs, dict):
                body.pop('thinking')
                if thinking.get('type') == 'disabled':
                    body['chat_template_kwargs'] = {**kwargs, 'enable_thinking': False}
                    body.pop('reasoning_effort', None)
        if 'reasoning_effort' in body:
            body['reasoning_effort'] = effort_map.get(str(body['reasoning_effort']).lower(), 'max')
    elif endpoint == 'responses':
        if body.get('stream') is None:
            body['stream'] = False
        reasoning = body.get('reasoning')
        if reasoning is None:
            reasoning = {}
        if isinstance(reasoning, dict):
            effort = reasoning.get('effort')
            mapped = 'high' if effort is None else effort_map.get(str(effort).lower(), 'max')
            body['reasoning'] = {**reasoning, 'effort': 'high' if mapped == 'max' else mapped}
    fixed = {'temperature': 1.0, 'top_p': .95}
    if endpoint in ('chat/completions', 'responses'):
        fixed.update(frequency_penalty=0, presence_penalty=0)
    if endpoint == 'chat/completions':
        fixed['n'] = 1
    for key, value in fixed.items():
        if key in body:
            body[key] = value
    if endpoint in ('chat/completions', 'responses'):
        choice = body.get('tool_choice')
        name = (choice.get('function', choice) if isinstance(choice, dict) else None)
        if (isinstance(choice, dict) and choice.get('type') == 'function'
                and isinstance(name, dict) and name.get('name')):
            body['tool_choice'] = 'required'
    if endpoint == 'chat/completions' and body.get('stream') is True and stream_usage is not None:
        opts = body.get('stream_options')
        if opts is None and 'stream_options' not in body:
            body['stream_options'] = {'include_usage': stream_usage}
        elif isinstance(opts, dict) and 'include_usage' not in opts:
            opts['include_usage'] = stream_usage


def _adapt_dynamo_media_wire(body, endpoint, chat_video):
    for path, part, _ in media_parts(body, endpoint):
        mode = part['type']
        kind = IMAGE_OR_VIDEO[mode]
        if kind == 'video' and not (endpoint == 'chat/completions' and chat_video):
            raise ShimMediaError('video_not_supported', 400, path)
        if endpoint == 'chat/completions':
            field = kind + '_url'
            if isinstance(part.get(field), str):
                part[field] = {'url': part[field]}
        elif endpoint == 'responses' and mode == 'input_image':
            value = part.get('image_url')
            if isinstance(value, dict) and isinstance(value.get('url'), str):
                part['image_url'] = value['url']
                if 'detail' not in part and 'detail' in value:
                    part['detail'] = value['detail']
            if not isinstance(part.get('image_url'), str) and part.get('file_id'):
                raise ShimMediaError('media_reference_not_supported', 400, path + '.file_id')
            part.setdefault('detail', 'auto')


def _adapt_responses_media_wire(body):
    # Visit only protocol media slots, never nested schemas or tool arguments.
    for _, part, _ in media_parts(body, 'responses'):
        if part['type'] == 'input_image':
            value = part.get('image_url')
            if isinstance(value, dict) and isinstance(value.get('url'), str):
                part['image_url'] = value['url']
                if 'detail' not in part and 'detail' in value:
                    part['detail'] = value['detail']
            part.setdefault('detail', 'auto')


async def prepare_backend_request(body, endpoint, policy, identity, client_headers, media,
                                  *, authorized_history_expanded=False):
    """Prepare one already selected binding. Fail without dispatching on mismatch.

    For Shim-owned Responses, the history layer must replace the public ID
    with full chronological input and arrange persistence under public store
    semantics before opting in via authorized_history_expanded.
    """
    if not isinstance(body, dict):
        raise ProtocolError(None, 'Request body must be an object.')
    if endpoint not in policy.endpoints:
        raise ProtocolError(None, 'This endpoint is not enabled for the selected backend.')
    dynamo = policy.target == 'dynamo-contract'
    if dynamo:
        client_headers = ((k, v) for k, v in client_headers
                          if k.lower().replace('_', '-') not in _NATIVE_AGENT_HEADERS)
    bound = bind_request(policy.binding, identity, client_headers)
    outbound = deepcopy(body)
    outbound['model'] = bound.binding.model_id
    outbound = early_responses(outbound, endpoint, policy.target)
    if endpoint == 'responses' and (policy.target != 'legacy' or bound.binding.model_id == 'kimi-k3.1-pro'):
        _adapt_responses_media_wire(outbound)
    if endpoint in _GENERATE:
        if bound.binding.model_id == 'kimi-k3.1-pro':
            _adapt_kimi(outbound, endpoint, policy.kimi_default_stream_usage)
        elif policy.target != 'legacy':
            outbound = adapt_ds_sampling(outbound, '/v1/' + endpoint)

    if endpoint == 'responses' and policy.responses_history == 'shim':
        if not authorized_history_expanded or 'previous_response_id' in outbound or 'previous_input_messages' in outbound:
            raise ProtocolError('previous_response_id', 'Resolve and expand authorized history before selecting this backend.')
        outbound['store'] = False
    elif endpoint == 'responses' and policy.responses_history == 'stateless':
        for field in ('previous_response_id', 'conversation', 'previous_input_messages'):
            if outbound.get(field) is not None:
                error = ProtocolError(field, 'This service requires the full conversation in input.')
                error.error['error']['code'] = 'unsupported_parameter'
                raise error
            outbound.pop(field, None)
        outbound['store'] = False

    if dynamo:
        # Only registered gateway inputs go through the internal extension.
        outbound.pop('nvext', None)
        outbound.pop('cache_salt', None)
        if policy.measured_usage:
            outbound['nvext'] = {'require_measured_usage': True}
        # Native Dynamo Responses exposes generated reasoning only when its
        # summary selector is present (the emitted wire is reasoning_text).
        # DeepSeek's public default includes that text without a selector.
        # This model policy belongs here, not in the shared Dynamo converter.
        if endpoint == 'responses' and bound.binding.model_id in (
                'deepseek-v4.1-flash-1017', 'deepseek-v4.1-flash', 'deepseek-4.1-flash'):
            if outbound.get('input') is None and isinstance(outbound.get('instructions'), str) and outbound['instructions']:
                # The public protocol allows instructions alone; Dynamo's
                # native request type still requires an input collection.
                outbound['input'] = []
            reasoning = outbound.get('reasoning')
            if reasoning is None:
                outbound['reasoning'] = {'summary': 'auto'}
            elif isinstance(reasoning, dict) and reasoning.get('effort') != 'none' and reasoning.get('summary') is None:
                reasoning['summary'] = 'auto'
        _adapt_dynamo_media_wire(outbound, endpoint, policy.dynamo_chat_video)

    scope = None
    if policy.media_owner == 'worker':
        scope = _opaque_id(policy.binding.hmac_key, 'media-worker', identity.tenant_id,
                           bound.binding.namespace)[3:]
    rewrites = await media.transform(outbound, api=endpoint, owner=policy.media_owner, scope=scope)
    if dynamo and rewrites:
        # A Kimi animation can become a video during conversion. Recheck the
        # effective wire before dispatch, including that newly created part.
        _adapt_dynamo_media_wire(outbound, endpoint, policy.dynamo_chat_video)
    return PreparedRequest(outbound, bound, endpoint, tuple(rewrites))


def add_upstream_400_metadata(public_error, status, upstream_body, prepared):
    """Attach safe diagnostics to an already sanitized error container."""
    diagnostic = diagnose_bad_request(status, upstream_body, endpoint=prepared.endpoint,
                                      request_id=prepared.bound.request_id)
    if diagnostic is None:
        return public_error
    return {**public_error, 'param': diagnostic.param, 'request_id': diagnostic.request_id}
