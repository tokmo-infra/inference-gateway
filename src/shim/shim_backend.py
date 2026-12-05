"""Request preparation for the pinned Router and Dynamo HTTP contracts.

Call before existing Shim tool validation. The caller still owns auth, history,
deadline, transport and the public response envelope.
"""

import asyncio
from copy import deepcopy
from dataclasses import dataclass
from typing import Literal

from .shim_binding import BindingConfig, BoundRequest, _opaque_id, bind_request
from .shim_diagnostics import diagnose_bad_request
from . import kimi_policy, deepseek_controls, glm_policy
from .shim_media_adapter import IMAGE_OR_VIDEO, ShimMediaError, media_parts
from .shim_protocol import ProtocolError, adapt_ds_sampling, adapt_responses
from shim_media.media_formats import KIMI_PROCESS_SECONDS


ROUTER_REVISION = 'b14e8e922ee5c573a5f3309bf637008377030dd0'
DYNAMO_REVISION = 'c3341d9fc10b3e3c3b755ecd243e58e0a5ea87c7'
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
    max_stop_sequences: int | None = None
    responses_effort_in_template: bool = False

    @property
    def backend_revision(self):
        return {'router-contract': ROUTER_REVISION, 'dynamo-contract': DYNAMO_REVISION}.get(self.target)

    def __post_init__(self):
        if self.max_stop_sequences is not None and (type(self.max_stop_sequences) is not int or self.max_stop_sequences < 1):
            raise ValueError('max_stop_sequences must be positive')
        if type(self.responses_effort_in_template) is not bool or (self.responses_effort_in_template
                and not (self.target == 'legacy' and self.binding.binding.model_id in glm_policy.MODELS)):
            raise ValueError('template-only Responses effort requires a native GLM binding')
        dynamo = self.target == 'dynamo-contract'
        if self.target not in ('legacy', 'router-contract', 'dynamo-contract'):
            raise ValueError('unknown backend target')
        if (self.target != 'legacy' and self.binding.binding.model_id == kimi_policy.MODEL
                and self.binding.binding.profile != 'official-first-v1'):
            raise ValueError('K31 contract bindings require the official-first-v1 profile')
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
    policy_rewrites: tuple[str, ...] = ()


def early_responses(body, endpoint, target):
    """Canonicalize before existing prepare_response_tools; safe to invoke twice."""
    if endpoint == 'responses' and (target != 'legacy' or body.get('model') == 'kimi-k3.1-pro' or body.get('model') in glm_policy.MODELS):
        return adapt_responses(body)
    return body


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
    for path, part, _ in media_parts(body, 'responses'):
        if part['type'] == 'input_image':
            if body.get('model') == kimi_policy.MODEL:
                kimi_policy.image_detail(part, path)
                continue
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
    if endpoint == 'responses' and (policy.target != 'legacy' or bound.binding.model_id == 'kimi-k3.1-pro' or bound.binding.model_id in glm_policy.MODELS):
        _adapt_responses_media_wire(outbound)
    policy_rewrites = []
    if (endpoint in _GENERATE and bound.binding.model_id in glm_policy.MODELS
            and bound.binding.profile == 'official-first-v1'):
        policy_rewrites.extend(glm_policy.apply(outbound, endpoint))
        if endpoint == 'responses' and policy.responses_effort_in_template:
            outbound['reasoning'].pop('effort', None)
    if endpoint == 'chat/completions' and bound.binding.model_id in deepseek_controls.MODELS:
        messages = outbound.get('messages')
        for i, message in enumerate(messages if isinstance(messages, list) else []):
            if not isinstance(message, dict) or message.get('role') != 'assistant':
                continue
            if 'reasoning' in message and 'reasoning_content' in message:
                alias, canonical = message['reasoning'], message['reasoning_content']
                if alias is not None and canonical is not None and alias != canonical:
                    raise ProtocolError(f'messages[{i}].reasoning', 'Conflicting reasoning fields.')
                if canonical is None:
                    message['reasoning_content'] = alias
                message.pop('reasoning')
    if endpoint in _GENERATE:
        if bound.binding.model_id == kimi_policy.MODEL and policy.target != 'legacy':
            policy_rewrites = kimi_policy.apply(outbound, endpoint, policy.kimi_default_stream_usage)
        elif (policy.target != 'legacy' and bound.binding.model_id in deepseek_controls.MODELS
              and bound.binding.profile == deepseek_controls.PROFILE):
            outbound, policy_rewrites = deepseek_controls.apply(outbound, endpoint)
        elif policy.target != 'legacy':
            outbound = adapt_ds_sampling(outbound, '/v1/' + endpoint)

    stop_key = {'chat/completions': 'stop', 'messages': 'stop_sequences'}.get(endpoint)
    stops = outbound.get(stop_key)
    if policy.max_stop_sequences is not None and isinstance(stops, list) and len(stops) > policy.max_stop_sequences:
        raise ProtocolError(stop_key, f'This backend supports at most {policy.max_stop_sequences} stop strings.')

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
        if (endpoint == 'responses' and bound.binding.profile == deepseek_controls.PROFILE
                and (outbound.get('reasoning') or {}).get('effort') == 'max'):
            # Pinned Responses enum has no max; canonical template args do.
            outbound['reasoning'].pop('effort')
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
    try:
        rewrites = await asyncio.wait_for(
            media.transform(outbound, api=endpoint, owner=policy.media_owner, scope=scope),
            KIMI_PROCESS_SECONDS if bound.binding.model_id == kimi_policy.MODEL else None)
    except asyncio.TimeoutError as exc:
        raise ShimMediaError('media_conversion_timeout', 504) from exc
    if dynamo and rewrites:
        # A Kimi animation can become a video during conversion. Recheck the
        # effective wire before dispatch, including that newly created part.
        _adapt_dynamo_media_wire(outbound, endpoint, policy.dynamo_chat_video)
    return PreparedRequest(outbound, bound, endpoint, tuple(rewrites), tuple(policy_rewrites))


def add_upstream_400_metadata(public_error, status, upstream_body, prepared):
    """Attach safe diagnostics to an already sanitized error container."""
    diagnostic = diagnose_bad_request(status, upstream_body, endpoint=prepared.endpoint,
                                      request_id=prepared.bound.request_id)
    if diagnostic is None:
        return public_error
    return {**public_error, 'param': diagnostic.param, 'request_id': diagnostic.request_id}
