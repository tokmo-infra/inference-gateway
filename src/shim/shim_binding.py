"""Bind one public Shim request to an already selected backend, without I/O.

Build a BindingConfig from server configuration and a TrustedRequestContext
from the authentication, request ID and history layers. Pass them, with the
parsed client header pairs, to bind_request(). Never construct either object
from raw client-supplied routing, tenant, request ID or session fields. The
session adapter may admit a tenant-local affinity hint before binding. This module
does not resolve models, authorize continuation IDs or dispatch requests.
"""

from dataclasses import dataclass, field
import hmac
import json
import re
from typing import Iterable, Literal


DYNAMO_SESSION_HEADER = "X-Dynamo-Session-ID"
TENANT_HEADER = "X-Tenant-ID"
HeaderPairs = tuple[tuple[str, str], ...]
_FIELD_NAME = re.compile(r"[!#$%&'*+.^_\x60|~0-9A-Za-z-]+", re.ASCII)
_INVALID_FIELD_VALUE = re.compile(r"[\x00-\x08\x0a-\x1f\x7f]")


def _require_text(name: str, value: str) -> None:
    if type(value) is not str or not value.strip():
        raise ValueError(f"{name} must be a nonblank string")


@dataclass(frozen=True, slots=True)
class BackendBinding:
    """Resolved binding ID, backend, model, profile, version and model namespace.

    The namespace is the stable cache scope. Share it only across bindings that
    may share cache state; use distinct namespaces for incompatible models or
    profiles. Binding IDs and policy versions may change within a cache scope.
    """

    binding_id: str
    backend: Literal["legacy", "dynamo"]
    model_id: str
    profile: str
    version: str
    namespace: str

    def __post_init__(self) -> None:
        if type(self.backend) is not str or self.backend not in ("legacy", "dynamo"):
            raise ValueError("backend must be 'legacy' or 'dynamo'")
        for name in ("binding_id", "model_id", "profile", "version", "namespace"):
            _require_text(name, getattr(self, name))


@dataclass(frozen=True, slots=True)
class BindingConfig:
    """One binding and its Dynamo gate, verified capability and shared key.

    Both Dynamo flags default to false. Set dynamo_capable only for a verified
    model, profile and public API combination; resolve config per combination
    if the capabilities differ. The HMAC key is at least 32 random bytes and
    must match across Shim replicas. Changing it changes both wire identifiers.
    Legacy needs neither the flags nor the key.
    """

    binding: BackendBinding
    dynamo_enabled: bool = False
    dynamo_capable: bool = False
    hmac_key: bytes | None = field(default=None, repr=False)

    def __post_init__(self) -> None:
        if not isinstance(self.binding, BackendBinding):
            raise TypeError("binding must be a BackendBinding")
        if type(self.dynamo_enabled) is not bool or type(self.dynamo_capable) is not bool:
            raise TypeError("Dynamo gate and capability must be booleans")
        if self.hmac_key is not None and (
            type(self.hmac_key) is not bytes or len(self.hmac_key) < 32
        ):
            raise ValueError("hmac_key must be at least 32 bytes")


@dataclass(frozen=True, slots=True)
class TrustedRequestContext:
    """Authenticated tenant, Shim request ID and optional authorized session key.

    The logical key is supplied by trusted session code after admitting a
    tenant-local routing hint, or history code after ownership checks. It does
    not itself authorize reading history. Use None when unavailable. Request IDs and
    public response continuation IDs are not logical session keys.
    """

    tenant_id: str
    request_id: str
    logical_session_key: str | None = None

    def __post_init__(self) -> None:
        _require_text("tenant_id", self.tenant_id)
        _require_text("request_id", self.request_id)
        if self.logical_session_key is not None:
            _require_text("logical_session_key", self.logical_session_key)


@dataclass(frozen=True, slots=True)
class BoundRequest:
    """Selected binding, trusted request ID, wire headers and cache/session metadata.

    Legacy results have no cache namespace or session ID. A Dynamo request
    always has a cache namespace and only has a session ID if a trusted key
    was supplied. Request ID is metadata for the caller's correlation policy.
    """

    binding: BackendBinding
    request_id: str
    headers: HeaderPairs
    cache_namespace: str | None = None
    session_id: str | None = None


class BindingNotAllowed(ValueError):
    """The selected Dynamo binding cannot be used under its current policy."""


def strip_spoofed_headers(headers: Iterable[tuple[str, str]]) -> HeaderPairs:
    """Drop all client tenant, request ID and Dynamo headers, preserving other pairs.

    Pass parsed pairs so duplicates are visible. Match case-insensitively and
    also reserve underscore spellings for intermediaries that alias them to
    hyphens. Invalid HTTP field names or control bytes in retained values raise
    ValueError. Apply ordinary HTTP forwarding rules (including removal of
    hop-by-hop fields and fields nominated by Connection) before binding.
    """
    clean = []
    for name, value in headers:
        if not isinstance(name, str) or not _FIELD_NAME.fullmatch(name):
            raise ValueError("invalid HTTP field name")
        reserved = name.lower().replace("_", "-")
        if reserved in ("x-tenant-id", "x-request-id") or reserved.startswith("x-dynamo-"):
            continue
        if not isinstance(value, str) or _INVALID_FIELD_VALUE.search(value):
            raise ValueError("invalid HTTP field value")
        clean.append((name, value))
    return tuple(clean)


def _opaque_id(key: bytes, purpose: str, *parts: str) -> str:
    # The versioned JSON tuple keeps fields unambiguous, even with Unicode or
    # embedded delimiters. Distinct purposes separate the cache and session IDs.
    message = json.dumps(
        ("shim-binding/v1", purpose, *parts), ensure_ascii=False, separators=(",", ":")
    ).encode("utf-8")
    return "v1." + hmac.new(key, message, "sha256").hexdigest()


def bind_request(
    config: BindingConfig,
    context: TrustedRequestContext,
    client_headers: Iterable[tuple[str, str]],
) -> BoundRequest:
    """Build metadata and headers for exactly the configured backend.

    A disabled Dynamo gate, missing verified capability or missing HMAC key
    raises BindingNotAllowed. No alternate binding is selected. This helper
    has no retry or dispatch path. For Dynamo the caller must prevent a client
    body cache salt from overriding the trusted header namespace; this API
    neither reads nor changes request bodies.
    """
    if not isinstance(config, BindingConfig) or not isinstance(context, TrustedRequestContext):
        raise TypeError("expected BindingConfig and TrustedRequestContext")
    binding = config.binding
    if binding.backend == "legacy":
        return BoundRequest(binding, context.request_id, strip_spoofed_headers(client_headers))

    if not config.dynamo_enabled:
        raise BindingNotAllowed("Dynamo gate is disabled")
    if not config.dynamo_capable:
        raise BindingNotAllowed("Dynamo capability is not enabled for this binding")
    key = config.hmac_key
    if key is None:
        raise BindingNotAllowed("Dynamo HMAC key is missing")

    headers = strip_spoofed_headers(client_headers)
    scope = (context.tenant_id, binding.namespace)
    cache_namespace = _opaque_id(key, "cache-namespace", *scope)
    headers += ((TENANT_HEADER, cache_namespace),)
    session_id = None
    if context.logical_session_key is not None:
        session_id = _opaque_id(key, "session", *scope, context.logical_session_key)
        headers += ((DYNAMO_SESSION_HEADER, session_id),)
    return BoundRequest(binding, context.request_id, headers, cache_namespace, session_id)
