"""Freeze public diagnostic paths from the Python reference, never backend prose."""
import gzip
import hashlib
import itertools
import json
from pathlib import Path
from shim import shim_diagnostics as reference

ROOT = Path(__file__).resolve().parents[2]
PARAMS = [None, 'temperature', 'messages[0].content[2].image_url.url',
    'messages.0.content.2.image_url.url', 'messages[0].tool_calls[1].function.arguments',
    'tools[0].function.parameters', 'tools[0].function.parameters.secret', 'text.format.schema',
    'input[0].output[0].text', 'metadata.secret', 'unknown', '__dict__',
    'messages[-1].role', 'messages[01].role', 'messages[1000000].role',
    'prompt_cache_options', 'prompt_cache_options.mode', 'prompt_cache_options.ttl',
    'prompt_cache_options.private_key']
DETAILS = [None, [], [{'loc':['body','messages',0,'content',2,'text']}],
    [{'loc':['body','unknown']}], [{'loc':['body','input',0,'content',0,'text']},
                                 {'loc':['body','input',1,'content',0,'text']}]]
rows=[]
for api,param,detail in itertools.product(reference._SCHEMAS,PARAMS,DETAILS):
    body={'error':{'param':param},'detail':detail}
    diagnostic=reference.diagnose_bad_request(400,body,endpoint=api,request_id='fixture')
    rows.append(dict(api=api,body=body,expected=diagnostic.param))
raw=''.join(json.dumps(r,separators=(',',':'))+'\n' for r in rows).encode()
Path(__file__).with_name('diagnostics.jsonl.gz').write_bytes(gzip.compress(raw,mtime=0))
(ROOT/'crates/gateway/src/protocol/diagnostic_fields.json').write_text(
    json.dumps(reference._SCHEMAS,indent=2)+'\n')
Path(__file__).with_name('diagnostics-provenance.json').write_text(json.dumps(dict(
    cases=len(rows),fixture_sha256=hashlib.sha256(raw).hexdigest(),
    reference_source_sha256=hashlib.sha256(Path(reference.__file__).read_bytes()).hexdigest()),indent=2)+'\n')
print(len(rows), 'diagnostic cases')
