"""Freeze synthetic Python reference behavior for the Rust migration."""
from copy import deepcopy
import hashlib
import gzip
import itertools
import json
from pathlib import Path
import random
import subprocess

from shim import kimi_policy
from shim.shim_protocol import adapt_ds_sampling, adapt_responses, ProtocolError

ROOT = Path(__file__).resolve().parents[2]
OUT = Path(__file__).with_name('policies.jsonl')
rows = []


def record(op, api, body, usage=None):
    value = deepcopy(body)
    row = dict(op=op, api=api, body=body, stream_usage=usage)
    try:
        if op == 'ds':
            value = adapt_ds_sampling(value, '/v1/' + api)
        elif op == 'kimi':
            row['rewrites'] = kimi_policy.apply(value, api, usage)
        else:
            value = adapt_responses(value)
        row['expected'] = value
    except ProtocolError as error:
        row['error'] = dict(status=error.status, code=error.error['error']['code'],
                            param=error.param, message=error.message)
    rows.append(row)


rng = random.Random(20261205)
missing = object()
efforts = [missing, None, 'none', 'NONE', 'minimal', 'low', 'high', 'max', 'invalid', 0, False, {}]
temperatures = [missing, None, 0, 0.3, 1, 1.0, 2, 3, -1, '1', False]
templates = [missing, None, False, {}, {'thinking': True}, {'thinking': False},
    {'enable_thinking': False}, {'enable_thinking': None}, {'thinking': False, 'enable_thinking': True},
    {'reasoning_effort': 'none'}, {'reasoning_effort': 'max'}, {'reasoning_effort': 'wrong'},
    {'thinking': 'false'}, {'enable_thinking': 0}, {'preserve': '原样'}]
thinking = [missing, None, False, {}, {'type': 'enabled'}, {'type': 'disabled'},
    {'type': 'adaptive'}, {'type': 'enabled', 'extra': 1}, {'type':'enabled','budget_tokens':1024},
    {'type':'enabled','budget_tokens':1023}, {'type':'enabled','budget_tokens':1024.0},
    {'type':'enabled','budget_tokens':1024,'display':'omitted'}, {'type':'disabled','display':'invalid'}]
for api in ['chat/completions', 'responses', 'messages']:
    for index in range(5000):
        body = {'model':'deepseek-v4.1-flash-1017', 'messages':[{'role':'user','content':'保留文本'}]}
        for key, choices in [('temperature', temperatures), ('chat_template_kwargs', templates),
                             ('thinking', thinking), ('max_tokens', [missing, None, 1024, 1025, -1, True, 1024.0])]:
            selected = rng.choice(choices)
            if selected is not missing:
                body[key] = deepcopy(selected)
        effort = rng.choice(efforts)
        if effort is not missing:
            if api == 'chat/completions': body['reasoning_effort'] = effort
            else: body['reasoning' if api == 'responses' else 'output_config'] = {'effort': effort}
        if index % 9 == 0: body['top_p'] = rng.choice([None, 0.5, 0.95])
        record('ds', api, body)
    for index in range(1800):
        body = {'model':'kimi-k3.1-pro','messages':[{'role':'developer','content':'rules'}]}
        for key, choices in [('stream',[missing,True,False,None,0,'true']),
                             ('temperature',temperatures),('top_p',[missing,.95,1,None,True]),
                             ('chat_template_kwargs',[missing,None,{}, {'enable_thinking':False},
                               {'reasoning_effort':'low'}, {'thinking_effort':'max'},
                               {'thinking_effort':'low','reasoning_effort':'max'}, {'preserve':True}]),
                             ('thinking',[missing,missing,missing,None,{'type':'enabled'}]),
                             ('tool_choice',[missing, 'auto','none','required',{'type':'auto'},{'type':'any'}, {'type':'tool','name':'f'}]),
                             ('stream_options',[missing,{},None,{'include_usage':False}])]:
            selected = rng.choice(choices)
            if selected is not missing: body[key] = deepcopy(selected)
        effort = rng.choice([missing, 'low','high','max','none',None,False])
        if effort is not missing:
            if api == 'chat/completions': body['reasoning_effort'] = effort
            else: body['reasoning' if api == 'responses' else 'output_config'] = {'effort':effort}
        record('kimi', api, body, rng.choice([None, False, True]))
    for effort in [missing, 'low','high','max']:
        body={'model':'kimi-k3.1-pro','stream':True,'messages':[{'role':'developer','content':'rules'}]}
        if effort is not missing:body['chat_template_kwargs']={'reasoning_effort':effort}
        for usage in [None, False, True]: record('kimi',api,deepcopy(body),usage)

for nested, top in itertools.product([None, 1, {}, {'name':'f'}, {'strict':True}, {'strict':1},
    {'parameters':{'a':1}}, {'parameters':{'a':1.0}}, {'type':'custom'}, {'function':{}}],
    [{}, {'strict':1}, {'strict':True}, {'parameters':{'a':1}}, {'type':'function','name':'f'}]):
    tool = {'type':'function', 'function':nested, **top}
    record('responses','responses',{'tools':[tool], 'tool_choice':deepcopy(tool),
        'input':[{'role':'assistant','content':[{'type':'output_text','text':'x'}]},
                 {'role':'assistant','content':[]}, {'role':'user','content':'unchanged'}]})
for api in ('chat/completions', 'responses', 'messages'):
    for top_p in (0, 0.0, False, .2, .95):
        record('kimi', api, {'model':'kimi-k3.1-pro', 'top_p':top_p}, None)

# Adaptive is a Messages control, preserved for the native backend along with
# its display mode and effort. It does not require an enabled-mode token budget.
for display, effort, stream in itertools.product([None, 'omitted', 'summarized'],
                                                [None, 'low', 'high', 'max'], [False, True]):
    body = {'model': 'kimi-k3.1-pro', 'thinking': {'type': 'adaptive'},
            'stream': stream, 'max_tokens': 1}
    if display is not None:
        body['thinking']['display'] = display
    if effort is not None:
        body['output_config'] = {'effort': effort}
    record('kimi', 'messages', body)
for api in ('chat/completions', 'responses'):
    record('kimi', api, {'model': 'kimi-k3.1-pro', 'thinking': {'type': 'adaptive'}})

OUT.write_text(''.join(json.dumps(row,ensure_ascii=False,separators=(',',':'))+'\n' for row in rows))
OUT.with_suffix('.jsonl.gz').write_bytes(gzip.compress(OUT.read_bytes(),mtime=0))
Path(__file__).with_name('provenance.json').write_text(json.dumps({
    'reference_commit':subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True).strip(),
    'cases':len(rows),'seed':20261205,'fixture_sha256':hashlib.sha256(OUT.read_bytes()).hexdigest(),
    'source_sha256':{name:hashlib.sha256((ROOT/'src/shim'/name).read_bytes()).hexdigest()
                     for name in ['shim_protocol.py','kimi_policy.py']},
    'scope':'Synthetic policy differential cases; not a replacement for real HTTP/engine acceptance.'},indent=2)+'\n')
print(len(rows), 'reference cases')
