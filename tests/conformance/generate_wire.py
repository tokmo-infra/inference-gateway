"""Synthetic frozen wire cases for Rust errors, usage and fragmented SSE."""
from copy import deepcopy
import gzip
import json
from pathlib import Path

from shim import shim
from shim.shim_projection import SSEProjection, NativeSSEGuard, encode_event, project_response

rows=[]
apis=['chat/completions','responses','messages']
def add(row, operation):
    try: row['expected']=operation()
    except Exception: row['failed']=True
    rows.append(row)

texts=['backend /private/model KeyError secret', "Invalid value for 'temperature'", 'maximum context window',
       'grammar compilation failed', 'decoded media exceeds VLLM_MAX_MEDIA_REQUEST_DECODE_BYTES=1234 (5678 bytes)',
       'Permission denied; invalid API key', 'invalid inputs', "('body', 'max_tokens', 1)"]
for status in [200,301,400,401,403,404,405,408,413,422,429,499,500,503,504,599]:
    for text in texts:
        for api in apis:
            raw=json.dumps({'error':{'message':text}})
            value=shim._neutral_error(status,raw.encode(),'/v1/'+api)
            rows.append(dict(op='error',api=api,status=status,raw=raw,expected={'status':value[0],'body':value[1]}))
for kind in ['rate_limit_error','overloaded_error','not_found_error','invalid_request_error','context_length_exceeded','secret']:
    for text in texts:
        for event in [{'error':{'type':kind,'message':text}},
                      {'type':'error','error':{'type':kind,'message':text}},
                      {'type':'error','code':kind,'message':text},
                      {'object':'error','type':kind,'message':text},
                      {'type':'response.failed','response':{'status':'failed','error':{'code':kind,'message':text}}}]:
            result=deepcopy(event);shim._san_event(result)
            rows.append(dict(op='sanitize',body=event,expected=result))

for api in apis:
    for deepseek in (False,True):
        for cached in [0,5,10,11,-1,None,True,1.0]:
            usage=({'input_tokens':5,'cache_read_input_tokens':cached,'output_tokens':2,'cache_creation_input_tokens':None}
                   if api=='messages' else
                   {('prompt_tokens' if api=='chat/completions' else 'input_tokens'):10,
                    ('completion_tokens' if api=='chat/completions' else 'output_tokens'):2,
                    ('prompt_tokens_details' if api=='chat/completions' else 'input_tokens_details'):{'cached_tokens':cached},
                    'total_tokens':12,'output_tokens_details':{'reasoning_tokens':None}})
            body={'id':'r','usage':usage,'created_at':1796444.75,'choices':[{'message':{'reasoning_content':'思考'}}]}
            add(dict(op='project',api=api,deepseek=deepseek,body=body),lambda b=body,a=api,d=deepseek:project_response(b,a,d))

chat_usage={'prompt_tokens':10,'completion_tokens':2,'total_tokens':12,'prompt_tokens_details':{'cached_tokens':5}}
message_usage={'input_tokens':5,'cache_read_input_tokens':5,'output_tokens':2}
response_usage={'input_tokens':10,'output_tokens':2,'total_tokens':12,'input_tokens_details':{'cached_tokens':5}}
base={
 'chat/completions':[
  {'choices':[{'index':0,'delta':{'content':'中文🙂','reasoning_content':''},'finish_reason':None}]},
  {'choices':[{'index':0,'delta':{},'finish_reason':'stop'}]}, {'choices':[],'usage':chat_usage},'[DONE]'],
 'responses':[
  {'type':'response.created','response':{'id':'r','status':'in_progress','created_at':123.4}},
  {'type':'response.output_text.delta','delta':'中文🙂'},
  {'type':'response.completed','response':{'id':'r','status':'completed','created_at':123.4,'output':[],'usage':response_usage}}],
 'messages':[
  {'type':'message_start','message':{'id':'m','usage':message_usage}},
  {'type':'content_block_delta','index':0,'delta':{'type':'text_delta','text':'中文🙂'},'usage':message_usage},
  {'type':'message_delta','delta':{'stop_reason':'end_turn'},'usage':message_usage},{'type':'message_stop'}]
}
for api in apis:
 for native in (False,True):
  for deepseek in (False,True):
   for include in (False,True):
    full=base[api]
    variants=[full,full[:-1],full+[{'type':'ping','choices':[]}],
      full[:1]+[{'type':'error','error':{'type':'overloaded_error','message':'private backend secret'}}],
      [{'choices':[{'index':0,'delta':{},'finish_reason':'stop'}]},'[DONE]'] if api=='chat/completions' else full]
    for index,events in enumerate(variants):
     wire=b''.join(encode_event('' if api=='chat/completions' else (event.get('type','') if isinstance(event,dict) else ''),event) for event in events)
     if index==0:wire=b': heartbeat\n\n'+wire
     for fragment in (1,3,17,65536):
      raw=wire.replace(b'\n',b'\r\n')
      def run():
       cls=NativeSSEGuard if native else SSEProjection
       p=cls(api,deepseek=deepseek,include_usage=include)
       return (b''.join(p.feed(raw[i:i+fragment]) for i in range(0,len(raw),fragment))+p.feed(b'',final=True)).decode()
      add(dict(op='stream',api=api,native=native,deepseek=deepseek,include_usage=include,wire=raw.decode(),fragment=fragment),run)

path=Path(__file__).with_name('wire.jsonl.gz')
path.write_bytes(gzip.compress(''.join(json.dumps(r,ensure_ascii=False,separators=(',',':'))+'\n' for r in rows).encode(),mtime=0))
print(len(rows),'wire reference cases')
