"""Admit an opt-in tenant-local affinity hint, never an identity credential."""
import json

from .shim_protocol import ProtocolError

PUBLIC_HEADERS = frozenset({'x-session-id', 'thread-id', 'x-claude-code-session-id'})


def logical_session_key(headers, configured_header):
    """The caller supplies the authenticated tenant separately to bind_request.

    A client may choose affinity within that tenant; this hint never grants
    access to history, selects a tenant, or changes the cache namespace.
    Internal Dynamo headers and response/request IDs are not accepted inputs.
    """
    if configured_header is None:
        return None
    if not isinstance(configured_header, str) or configured_header.lower() not in PUBLIC_HEADERS:
        raise ValueError('session_affinity_header must select a supported public session header')
    name = configured_header.lower()
    nominated = {v.strip().lower().replace('_', '-')
                 for k, line in headers.items() if k.lower() == 'connection'
                 for v in line.split(',')}
    if name in nominated:
        return None
    values = [(k, v) for k, v in headers.items() if k.lower().replace('_', '-') == name]
    if not values:
        return None
    if len(values) != 1 or values[0][0].lower() != name:
        raise ProtocolError(None, 'Ambiguous session affinity header.')
    value = values[0][1]
    if (not value or value != value.strip() or len(value.encode('utf-8')) > 1024
            or any(ord(c) < 32 or ord(c) == 127 for c in value)):
        raise ProtocolError(None, 'Invalid session affinity header.')
    return json.dumps([name, value], ensure_ascii=False, separators=(',', ':'))
