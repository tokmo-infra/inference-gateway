"""Apply bounded hooks to the legacy HTTP/TLS edge without copying its policies.

Generate candidates first; deployment, draining and configuration changes are
operator actions. Anchors must match exactly once, otherwise fail closed.
"""
import argparse
import ast
from pathlib import Path


def replace_once(source, old, new):
    if source.count(old) != 1:
        raise ValueError("legacy source changed; review migration hook before applying")
    return source.replace(old, new, 1)


def patch(source, kind):
    if "from delegation import" in source:
        raise ValueError("migration hook already installed")
    anchor = "from responses_tools import CompatError, prepare as prepare_response_tools\n"
    source = replace_once(source, anchor, anchor + "from delegation import delegated_model, forwarding_headers\n")
    if kind == "http":
        anchor = '    response_tools = None\n    if request.method == "POST" and request.path.endswith("/chat/completions"):\n'
        source = replace_once(source, anchor, '''    response_tools = None
    try:
        _delegated_body = json.loads(raw) if request.method == "POST" and raw else None
    except (ValueError, UnicodeError):
        _delegated_body = None
    _delegated = delegated_model(_delegated_body, rules())
    if _delegated:
        body, model = _delegated_body, _delegated
        rewrites = ["delegate:shim"]
        # Keep the original body: model aliasing, defaults, thinking, tools and
        # protocol conversion belong to the selected new Shim.
    elif request.method == "POST" and request.path.endswith("/chat/completions"):
''')
        anchor = '    fwd = {k: v for k, v in request.headers.items() if k.lower() not in HOP}\n'
        source = replace_once(source, anchor, anchor + '    if _delegated:\n        fwd = forwarding_headers(request)\n')
    elif kind == "tls":
        anchor = '    response_tools = None\n    if api == "chat":\n'
        source = replace_once(source, anchor, '''    response_tools = None
    _delegated = delegated_model(body, rules())
    if _delegated:
        # Caller/model authorization has already run; preserve its ledger and
        # include_usage enforcement, but leave all model policy to the new Shim.
        rewrites.append("delegate:shim")
    elif api == "chat":
''')
        anchor = '    fwd.update(xhdr)\n    fwd["Accept-Encoding"] = "identity"'
        source = replace_once(source, anchor, '    fwd.update(xhdr)\n    if _delegated:\n        fwd = forwarding_headers(request, caller=caller)\n    fwd["Accept-Encoding"] = "identity"')
    else:
        raise ValueError("unknown listener kind")
    ast.parse(source)
    return source


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=("http", "tls"))
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    with args.destination.open("x") as output:
        output.write(patch(args.source.read_text(), args.kind))
