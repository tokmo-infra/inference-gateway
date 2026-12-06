"""Generate an opt-in audit candidate from a legacy HTTP/TLS entrypoint."""
import argparse
import ast
from pathlib import Path


def patch(source, kind):
    if kind not in ("http", "tls"):
        raise ValueError("unknown legacy edge type")
    if "import failure_capture" in source:
        raise ValueError("failure capture is already installed")
    source = insert(source, "from responses_tools import CompatError, prepare as prepare_response_tools\n",
                    "import failure_capture\n")
    handler = "async def handle(request: web.Request):\n"
    source = unique(source, handler, f'@failure_capture.wrap("legacy_{kind}")\n' + handler)
    if kind == "http":
        source = insert(source, "    raw = await request.read()\n",
                        '    failure_capture.body(request, "request", raw)\n'
                        '    failure_capture.fields(request, stage="ingress_validation")\n')
        source = insert(source, '    upstream = route_for(model, rules(), _skey)\n',
                        '    failure_capture.fields(request, model=model, upstream=upstream, stage="upstream_send")\n')
        anchor = '                                    allow_redirects=False) as up:'
        pos = source.find(anchor)
        if pos < 0:
            raise ValueError("legacy HTTP upstream call changed")
        # Some revisions have a trailing comment on this line.
        line = source[pos:source.index("\n", pos)+1]
        source = insert(source, line,
                        '                failure_capture.fields(request, upstream_status=up.status, stage="upstream_response")\n'
                        '                failure_capture.upstream_headers(request, up.headers)\n')
        anchor = "                    ret, eobj, cls = _neutral_error(up.status, eraw, request.path)\n"
        source = unique(source, anchor,
                        '                    failure_capture.body(request, "upstream", eraw, len(eraw) >= _ERR_READ_MAX)\n'
                        '                    failure_capture.fields(request, stage="upstream_http")\n' + anchor)
        # The exception branch swallows an upstream EOF after it closes the wire.
        anchor = '        if resp is not None and resp.prepared:\n            # SHIM_MIDSTREAM_01'
        source = unique(source, anchor,
                        '        failure_capture.fields(request, error_class=type(e).__name__)\n'
                        '        if resp is not None and resp.prepared:\n'
                        '            _client_gone = request.transport is None or request.transport.is_closing()\n'
                        '            failure_capture.fields(request, stage="client_stream" if _client_gone else "upstream_stream",\n'
                        '                                   effective_status=499 if _client_gone else 502, sent_status=resp.status)\n'
                        '            # SHIM_MIDSTREAM_01')
    else:
        source = insert(source, 'async def _handle(request, started, rid):\n',
                        '    failure_capture.fields(request, request_id=rid, stage="ingress_validation")\n')
        source = insert(source, '    caller, auth, deny = identify(request)\n',
                        '    if not deny:\n        failure_capture.fields(request, caller=caller, auth_method=auth)\n')
        anchor = '    big = len(raw) >= PARSE_OFFLOAD\n'
        source = unique(source, anchor, '    failure_capture.body(request, "request", raw)\n' + anchor)
        source = insert(source, '    stream_req = q["stream"]\n',
                        '    failure_capture.fields(request, model=q.get("model"), upstream=upstream, stage="upstream_send")\n')
        source = insert(source, '            async with sess.request("POST", upstream + rpath, data=q["out"], headers=q["fwd"], allow_redirects=False) as up:\n',
                        '                failure_capture.fields(request, upstream_status=up.status, stage="upstream_response")\n'
                        '                failure_capture.upstream_headers(request, up.headers)\n')
        anchor = '                    cs, code, msg, et, err = _upstream_reply(up.status, bytes(eb))\n'
        source = unique(source, anchor,
                        '                    if request.get(failure_capture.STATE) is not None:\n'
                        '                        failure_capture.body(request, "upstream", bytes(eb), len(eb) >= UP_ERR_READ)\n'
                        '                    failure_capture.fields(request, stage="upstream_http")\n' + anchor)
        anchor = '            raise _StreamAbort(err) from e\n'
        source = unique(source, anchor,
                        '            failure_capture.fields(request, stage="client_stream" if phase == "client" else "upstream_stream",\n'
                        '                                   effective_status=499 if phase == "client" else 502,\n'
                        '                                   sent_status=status, error_class=en)\n' + anchor)
        anchor = '        status, err = 502, f"upstream_error:{en}"\n'
        source = insert(source, anchor, '        failure_capture.fields(request, error_class=en)\n')
    ast.parse(source)
    return source


def unique(source, anchor, replacement):
    if source.count(anchor) != 1:
        raise ValueError(f"legacy source changed; review anchor: {anchor.strip()!r}")
    return source.replace(anchor, replacement, 1)


def insert(source, anchor, new):
    return unique(source, anchor, anchor + new)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=("http", "tls"))
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    candidate = patch(args.source.read_text(), args.kind)
    with args.destination.open("x") as output:
        output.write(candidate)
