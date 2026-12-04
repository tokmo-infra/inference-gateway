"""Gateway-side model selection and rendezvous affinity across Router replicas."""
import hashlib


def pick_pool(urls, session_key):
    # Preserve the deployed hash so a new Shim maps warm sessions the same way.
    return max(urls, key=lambda url: hashlib.md5((session_key + '|' + url).encode('utf-8', 'ignore')).digest())


def route_for(model, rules, session_key='', *, default_upstream):
    fallback = rules.get('default_route', default_upstream)
    if isinstance(model, str):
        for name, target in rules.get('model_routes', {}).items():
            if model.lower() == name.lower():
                return (pick_pool(target, session_key) if target else fallback) if isinstance(target, list) else target
    return fallback
