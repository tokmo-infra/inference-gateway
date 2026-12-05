"""Freeze synthetic Responses tools, including interleaved and invalid SSE."""
from copy import deepcopy
import gzip
import itertools
import json
from pathlib import Path
from shim.responses_tools import prepare

rows = []
def add(row, run):
    try:
        row['expected'] = run()
    except Exception as e:
        row['failed'] = True
        if hasattr(e, 'error'):
            row['error'] = e.error
    rows.append(row)

tools = [None, [], 'invalid', [None], [{'type':'function','name':'lookup','parameters':{'type':'object'}}],
    [{'type':'custom','name':'freeform','format':{'type':'text'}}], [{'type':'local_shell'}],
    [{'type':'namespace','name':'workspace','tools':[{'type':'function','name':'lookup'}]}],
    [{'type':'namespace','name':'workspace','tools':[{'type':'custom','name':'freeform'}]}],
    [{'type':'web_search'}], [{'type':'custom','name':'bad name'}],
    [{'type':'function','name':'same'},{'type':'function','name':'same'}]]
choices = [None,'auto','none','required',{'type':'custom','name':'freeform'},
    {'type':'local_shell'},{'type':'function','name':'lookup'},
    {'type':'function','name':'lookup','namespace':'workspace'},
    {'type':'allowed_tools','mode':'auto','tools':[]}]
for ts,ch,inp in itertools.product(tools, choices, [[], 'hello', [{'type':'custom_tool_call','name':'freeform','call_id':'call','input':'你好🙂'}]]):
    body={'model':'fixture','input':inp,'tools':ts,'tool_choice':ch}
    def run(body=body):
        out,adapter,labels=prepare(body)
        return {'body':out,'adapter':adapter is not None,'labels':labels}
    add({'op':'prepare','body':body},run)

body={'input':'hello','tools':[{'type':'local_shell'},{'type':'custom','name':'freeform'},
    {'type':'namespace','name':'workspace','tools':[{'type':'function','name':'lookup'}]}], 'tool_choice':'auto'}
prepared,_,_=prepare(body)
shell_name,custom_name,function_name=[t['name'] for t in prepared['tools']]
shell_args=json.dumps({'action':{'type':'exec','command':['echo','你好'], 'env':{}}},ensure_ascii=False,separators=(',',':'))
custom_args=json.dumps({'input':'你好🙂'},ensure_ascii=False,separators=(',',':'))
items=[dict(type='function_call',id='s',call_id='cs',name=shell_name,arguments=shell_args,status='completed'),
       dict(type='function_call',id='c',call_id='cc',name=custom_name,arguments=custom_args,status='completed'),
       dict(type='function_call',id='f',call_id='cf',name=function_name,arguments='{}',status='completed')]
events=[{'type':'response.created','response':{'id':'r','status':'in_progress'}}]
for i,item in enumerate(items):
    events.append({'type':'response.output_item.added','output_index':i,'item':dict(item,arguments='',status='in_progress')})
for i in [1,2,0]:
    item=items[i]
    args=item['arguments']
    for part in [args[:2],args[2:]]:
        events.append({'type':'response.function_call_arguments.delta','item_id':item['id'],'output_index':i,'delta':part})
    events.extend([{'type':'response.function_call_arguments.done','item_id':item['id'],'output_index':i,'arguments':args},
                   {'type':'response.output_item.done','output_index':i,'item':item}])
events.append({'type':'response.completed','response':{'id':'r','status':'completed','output':items,'tools':prepared['tools'],'tool_choice':'auto'}})
variants=[events,events[:-1],events[:2]+[{'type':'error','code':'upstream_error','message':'failed'}]]
for kind in ('wrong-index','wrong-id','changed-final','missing-final-call','duplicate-item','invalid-json','changed-arguments'):
    ev=deepcopy(events)
    if kind=='wrong-index':ev[4]['output_index']=0
    if kind=='wrong-id':ev[4]['item_id']='missing'
    if kind=='changed-final':ev[-1]['response']['output'][0]['arguments']='{"action":{}}'
    if kind=='missing-final-call':ev[-1]['response']['output'].pop()
    if kind=='duplicate-item':ev.insert(3,deepcopy(ev[2]))
    if kind=='invalid-json':ev[6]['arguments']='not json'
    if kind=='changed-arguments':ev[6]['arguments']='{"input":"other"}'
    variants.append(ev)
for ev,fragment,crlf in itertools.product(variants,[1,3,17,65536],[False,True]):
    wire=': heartbeat\n\n'+''.join('event: '+e['type']+'\ndata: '+json.dumps(e,ensure_ascii=False,separators=(',',':'))+'\n\n' for e in ev)+'data: [DONE]\n\n'
    if crlf:wire=wire.replace('\n','\r\n')
    def run(wire=wire,fragment=fragment):
        _,adapter,_=prepare(body)
        raw=wire.encode()
        return (b''.join(adapter.feed_sse(raw[i:i+fragment]) for i in range(0,len(raw),fragment))+adapter.feed_sse(b'',final=True)).decode()
    add({'op':'stream','body':body,'wire':wire,'fragment':fragment},run)
for output in (items,items+[{'type':'function_call','name':'rt_unknown'}],dict(bad='output')):
    def run(output=output):
        _,adapter,_=prepare(body)
        return adapter.restore_response({'id':'r','output':output,'tools':prepared['tools'],'tool_choice':'auto'})
    add({'op':'restore','body':body,'response':{'id':'r','output':output,'tools':prepared['tools'],'tool_choice':'auto'}},run)
path=Path(__file__).with_name('tools.jsonl.gz')
path.write_bytes(gzip.compress(''.join(json.dumps(r,ensure_ascii=False,separators=(',',':'))+'\n' for r in rows).encode(),mtime=0))
print(len(rows),'Responses tools reference cases')
