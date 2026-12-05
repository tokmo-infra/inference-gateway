"""Migration hook: the legacy edge keeps authentication; a selected Shim owns policy.

This module does not authorize callers. TLS callers must already be authenticated
by the edge. Private HTTP keeps its existing network trust boundary and scopes
history by the presented credential, or by the direct peer when anonymous.
"""
import hashlib
import hmac
import os
from functools import lru_cache
from pathlib import Path


def delegated_model(body, rules):
    if not isinstance(body, dict) or not isinstance(body.get("model"), str):
        return None
    model = body["model"].lower()
    for alias, target in (rules.get("model_alias") or {}).items():
        if alias.lower() == model and isinstance(target, str):
            model = target.lower()
            break
    for selected in rules.get("delegated_models", []):
        if isinstance(selected, str) and selected.lower() == model:
            return selected
    return None


@lru_cache(maxsize=1)
def identity_key():
    key = Path(os.environ["SHIM_DELEGATION_IDENTITY_KEY_FILE"]).read_bytes()
    if not 32 <= len(key) <= 4096:
        raise ValueError("invalid delegation identity key")
    return key


def forwarding_headers(request, *, caller=None):
    key = identity_key()
    if caller is not None:
        if not isinstance(caller, str) or not caller:
            raise ValueError("authenticated caller required")
        principal = "tls:" + caller
    else:
        credential = next((request.headers.get(name) for name in
                           ("Authorization", "X-Tokmo-Caller-Key", "X-Api-Key")
                           if request.headers.get(name)), None)
        principal = "private:credential:" + credential if credential else "private:peer:" + (request.remote or "")
        if not credential and not request.remote:
            raise ValueError("private caller identity unavailable")
    tenant = "edge-" + hmac.new(key, b"shim-edge-principal/v1\0" + principal.encode(), hashlib.sha256).hexdigest()
    proof = hmac.new(key, b"shim-history-tenant/v1\0" + tenant.encode(), hashlib.sha256).hexdigest()
    # Rebuild the allowlist; never propagate client-supplied trusted/internal
    # headers or caller credentials. Preserve duplicate public session headers
    # so the Rust validator can reject ambiguity rather than silently choosing.
    from multidict import CIMultiDict
    result = CIMultiDict()
    nominated = {part.strip().lower().replace("_", "-") for value in request.headers.getall("Connection", [])
                 for part in value.split(",")}
    for name, value in request.headers.items():
        normalized = name.lower().replace("_", "-")
        if normalized in nominated:
            continue
        if normalized in ("content-type", "accept", "user-agent", "x-session-id",
                          "anthropic-version", "anthropic-beta"):
            result.add(name, value)
    result["X-Shim-History-Tenant"] = tenant
    result["X-Shim-History-Proof"] = proof
    result["Accept-Encoding"] = "identity"
    return result
