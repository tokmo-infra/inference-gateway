"""Add only the 63 LAN generation probe to the assembled candidate. Never modify the old registry."""
MODELS=['deepseek-v4.1-flash-1017','kimi-k3.1-pro','glm-5.3-flash','glm-5.3']
def attach(registry):
    from copy import deepcopy
    out=deepcopy(registry); rows=out['callers']; row=dict(listeners=['plain'],src_cidrs=['192.168.17.63/32'],paths=['/v1/chat/completions'],models=MODELS,plain_source_compat=True,max_body_bytes=65536)
    if 'canary-lan63' in rows and rows['canary-lan63']!=row:raise ValueError('conflicting monitor policy')
    rows['canary-lan63']=row;return out
