#!/usr/bin/env python3
"""llm-shim v1.1: 请求适配 + 按模型路由的转发层 (2026-08-25)
v1.1: ①reasoning_effort high→max 全局改写 ②model_routes 按模型选 router
v1.2 (2026-10-08): SHIM_ERRSAN_01 上游报错不再原样转发（中性文案、401/403→502）；SHIM_MIDSTREAM_01 回答发到一半出错时直接断开，
      不再往已发出的回答里拼 502；SHIM_HDR_01 内部路由头只回给机房内来源，不再透出上游的 Server 头
v1.3 (2026-10-16): SHIM_CANCEL_01 客户端断开时取消转发任务并关闭上游连接，含首响应前等待；与 TLS 入口保持一致
v1.4 (2026-10-18): SHIM_RESP_TOOLS_01 Responses 工具双向转换；不能支持的工具明确拒绝，转换失败不原样放行
原则: 普通成功流透传；Responses 按需修复 created_at 与工具协议；规则 mtime 热加载
"""
import asyncio, hmac, hashlib, ipaddress, json, os, re, time
from uuid import uuid4
from aiohttp import web, ClientSession, ClientTimeout

from .responses_tools import CompatError, prepare as prepare_response_tools
from .routing import route_for as select_route
from .shim_protocol import ProtocolError, adapt_ds_sampling, adapt_responses as canonical_responses
from .shim_diagnostics import diagnose_bad_request
from .shim_media_adapter import MediaAdapter, ShimMediaError
from .shim_contract import CONTRACT, ContractGateway, resolved_model
from .response_history import (HistoryCluster, HistoryError, HistoryEvents, HistoryTurn,
                               LocalHistory, PEER_PATH, is_shim_id, secret, unavailable)

DEFAULT_UPSTREAM = os.environ.get("SHIM_UPSTREAM", "http://127.0.0.1:8000")
PORT = int(os.environ.get("SHIM_PORT", "8080"))
RULES_PATH = os.environ.get("SHIM_RULES_PATH", "/opt/shim/shim_rules.json")
HOP = {"connection","keep-alive","proxy-authenticate","proxy-authorization","te",
       "trailer","trailers","transfer-encoding","upgrade","host","content-length"}

_rc = {"mtime": 0.0, "rules": {}}
def log(msg):
    # SHIM_LOGESC_01（10-04 对抗审查）：日志里有客户端原样传来的字符串（rw 里的 reasoning_effort/thinking.type、model、max_tokens、path），
    # 不转义换行就能往日志里伪造整行（tokmo-shim-exporter 据日志出指标和告警）。只转义 \r \n，其余原样：一条消息永远只占一行。
    msg = str(msg).replace("\r", "\\r").replace("\n", "\\n")
    print(f"[shim {time.strftime('%F %T')}] {msg}", flush=True)

# SHIM_RESP_CREATED_AT_01（10-06）：SGLang 的 /v1/responses 把 created_at 写成浮点（1791217510.0），OpenAI 规范是整数；
# New API（Go）按 int 解析失败会把 response.created/in_progress/completed 三个事件整个丢掉，客户端收不到「完成」、用量也丢。
# 只把 JSON 键 "created_at" 后面的浮点数改成整数；转义在字符串里的 \"created_at\" 不会命中（前面是反斜杠）。
_CA_RE = re.compile(rb'("created_at"\s*:\s*)(-?\d+(?:\.\d*)?(?:[eE][+-]?\d+)?)')
def _fix_created(b):
    if b'"created_at"' not in b:
        return b
    def sub(m):
        v = m.group(2)
        if b"." not in v and b"e" not in v and b"E" not in v:
            return m.group(0)
        try:
            return m.group(1) + str(int(float(v))).encode()
        except ValueError:
            return m.group(0)
    try:
        return _CA_RE.sub(sub, b)
    except Exception:
        return b

# SHIM_ERRSAN_01（10-08）：上游的非 2xx 错误体、流式回答里的 error 事件，不再原样转给下游。
#   ①SGLang/xgrammar 的报错会把客户传来的字符串原样带回（10-08 经 New API 实测：reasoning_effort、tool_choice、response_format、
#     logit_bias 四处都会）。New API 的「自动禁用渠道」按错误信息里的关键词（如 Permission denied）和 401 判定上游 key 失效：
#     客户只要在参数里写一个关键词，就能让广州渠道被自动禁用，全体客户停服。
#   ②报错会暴露后端：SGLang、上下文上限 1048576、源码路径。
# 做法：原文截断后写一行 UPSTREAM-BODY 日志给运维；下游只拿到按类别给的固定文案，里面只有固定字符串和白名单里的参数名。
#   401/403 改成 502：机房内部不做鉴权，出现就是我方内部故障；New API 见到 401 会直接禁用渠道。3xx 也按 502（不把内部 Location 透出去）。
_ERR_READ_MAX = 64 * 1024          # 上游错误体最多读 64 KiB（只用来分类和写日志）
_SSE_PEND_MAX = 1024 * 1024        # chat/messages 流式改写时，一行超过 1 MiB 还没换行：看行首，是报错就整行换掉，否则原样放行
_ERR_PARAMS = frozenset((
    "messages", "model", "tools", "tool_choice", "parallel_tool_calls", "response_format", "reasoning_effort",
    "max_tokens", "max_completion_tokens", "temperature", "top_p", "top_k", "min_p", "stop", "seed", "n",
    "logit_bias", "logprobs", "top_logprobs", "presence_penalty", "frequency_penalty", "repetition_penalty",
    "stream", "stream_options", "user", "chat_template_kwargs", "input", "instructions", "reasoning", "text",
    "max_output_tokens", "previous_response_id", "store", "system", "thinking", "metadata", "modalities"))
_PARAM_RES = (re.compile(r"\('body', '([A-Za-z_]{1,40})'"),
              re.compile(r"[Ii]nvalid value for '([A-Za-z_]{1,40})'"),
              re.compile(r"(?:^|\s)([A-Za-z_]{1,40}): "),
              re.compile(r"'([A-Za-z_]{1,40})'"))
_CTX_RE = re.compile(r"context length|context window|maximum context|too many tokens|prompt is too long|input is too long|"
                     r"maximum allowed length", re.I)
# 文案都是固定字符串；10-08 逐条对过 New API 默认的自动禁用关键词，一个都不含（测试里有断言）
_CTX_MSG = ("prompt is too long: the input plus max_tokens exceeds this model's maximum context length. "
            "Shorten the input or lower max_tokens.")

def _err_text(raw):
    """上游错误体 → 用来分类的文本（只在 shim 内部用，不回给下游）"""
    try:
        s = raw.decode("utf-8", "replace") if isinstance(raw, (bytes, bytearray)) else str(raw)
    except Exception:
        return ""
    try:
        j = json.loads(s)
    except Exception:
        return s
    if isinstance(j, dict):
        e = j.get("error")
        if isinstance(e, dict) and e.get("message") is not None:
            return str(e.get("message"))
        for k in ("message", "detail", "error"):
            if j.get(k) is not None:
                return str(j.get(k))
    return s

_GRAMMAR_RE = re.compile(r"grammar|json[_ ]schema", re.I)

def _err_param(text):
    if _GRAMMAR_RE.search(text):         # xgrammar 编译失败：一定是 response_format 写坏了
        return "response_format"
    for rx in _PARAM_RES:
        for i, m in enumerate(rx.finditer(text)):
            if m.group(1) in _ERR_PARAMS:
                return m.group(1)
            if i >= 20:
                break
    return None

_MEDIA_OVER_RE = re.compile(r"decoded media exceeds VLLM_MAX_MEDIA_REQUEST_DECODE_BYTES", re.I)
_MEDIA_BUDGET_RE = re.compile(r"VLLM_MAX_MEDIA_REQUEST_DECODE_BYTES=(\d{1,20})\s*\((\d{1,20}) bytes\)", re.I)

def _err_class(status, text):
    """→ (类别, 下游状态码, OpenAI 风格 type, code, message, param)"""
    # SHIM_MEDIA_OVER_01: 引擎拒超大media(解码后超VLLM_MAX_MEDIA_REQUEST_DECODE_BYTES),
    # router常把引擎400包成500; 属客户端入参过大,归413而非5xx(语义正确且不误报告警)
    if _MEDIA_OVER_RE.search(text):
        budget = _MEDIA_BUDGET_RE.search(text)
        detail = (f" Limit: {budget[1]} bytes; accounted at rejection: {budget[2]} bytes."
                  if budget else "")
        return "too_large", 413, "invalid_request_error", "request_too_large", \
            ("The aggregate decoded media exceeds the request memory budget." + detail +
             " Reduce image dimensions or unnecessary media in conversation history."), None
    if status in (400, 413, 422) and _CTX_RE.search(text):
        return "context", 400, "invalid_request_error", "context_length_exceeded", _CTX_MSG, "messages"
    if status in (400, 422):
        p = _err_param(text)
        if p:
            return "param", 400, "invalid_request_error", "invalid_parameter", f"Invalid value for parameter '{p}'.", p
        return "invalid", 400, "invalid_request_error", "invalid_request", \
            "The request is invalid. Check the parameters and the message format.", None
    if status == 404:
        return "not_found", 404, "invalid_request_error", "not_found", "The requested path or model was not found.", None
    if status == 405:
        return "method", 405, "invalid_request_error", "method_not_supported", "This HTTP method is not supported on this path.", None
    if status == 408:
        return "timeout", 408, "invalid_request_error", "request_timeout", "The request timed out.", None
    if status == 413:
        return "too_large", 413, "invalid_request_error", "request_too_large", "The request is too large.", None
    if status == 429:
        return "busy", 429, "rate_limit_error", "rate_limited", "The service is busy. Please retry shortly.", None
    if status == 503:
        return "unavailable", 503, "server_error", "service_unavailable", \
            "The service is temporarily unavailable. Please retry shortly.", None
    if status == 504:
        return "timeout", 504, "server_error", "upstream_timeout", "The upstream service timed out. Please retry.", None
    if 400 <= status < 500 and status not in (401, 403):
        return "client", status, "invalid_request_error", "request_failed", "The request could not be processed.", None
    return "upstream", 502 if (status in (401, 403) or status < 400 or status > 599) else status, \
        "server_error", "upstream_error", "The upstream service returned an error. Please retry.", None

_ANTH_TYPE = {"invalid_request_error": "invalid_request_error", "rate_limit_error": "rate_limit_error", "server_error": "api_error"}

def _err_obj(path, typ, code, msg, param):
    if path.endswith("/messages"):        # Anthropic 格式
        t = "not_found_error" if code == "not_found" else _ANTH_TYPE.get(typ, "api_error")
        return {"type": "error", "error": {"type": t, "message": msg}}
    return {"error": {"message": msg, "type": typ, "param": param, "code": code}}

def _neutral_error(status, raw, path):
    """上游非 2xx → (下游状态码, 错误体 dict, 类别)"""
    cls, ret, typ, code, msg, param = _err_class(status, _err_text(raw))
    return ret, _err_obj(path, typ, code, msg, param), cls

# 流里的报错：流已经开始了，没有整数 code 时按服务端问题（500）归类；上游给的类别在白名单里就保留（客户端据此决定重试还是报错）
_S_RATE = frozenset(("rate_limit_error", "rate_limit_exceeded", "rate_limited"))
_S_OVER = frozenset(("overloaded_error", "service_unavailable"))
_S_CLIENT = frozenset(("invalid_request_error", "invalid_prompt", "invalid_request", "invalid_parameter", "bad_request"))
_S_NOTFOUND = frozenset(("not_found_error", "not_found"))
_S_TOOBIG = frozenset(("request_too_large",))
_S_CTX = frozenset(("context_length_exceeded",))

def _stream_class(status, kinds, text):
    """→ _err_class 同样的 6 元组。status=上游给的整数 code 或 None；kinds=上游给的 type/code 字符串（小写）"""
    if kinds & _S_CTX or _CTX_RE.search(text):
        return _err_class(400, _CTX_MSG)
    if isinstance(status, int) and 400 <= status <= 599:
        return _err_class(status, text)
    if kinds & _S_RATE:
        return _err_class(429, text)
    if kinds & _S_OVER:
        return _err_class(503, text)
    if kinds & _S_NOTFOUND:
        return _err_class(404, text)
    if kinds & _S_TOOBIG:
        return _err_class(413, text)
    if kinds & _S_CLIENT:
        return _err_class(400, text)
    return _err_class(500, text)

def _kinds(*vals):
    return frozenset(str(v).lower() for v in vals if isinstance(v, str))

def _int_code(*vals):
    for v in vals:
        if isinstance(v, int) and not isinstance(v, bool):
            return v
        if isinstance(v, str) and v.isdigit() and len(v) == 3:
            return int(v)
    return None

_ANTH_KEEP = frozenset(("invalid_request_error", "not_found_error", "request_too_large", "rate_limit_error",
                        "api_error", "overloaded_error"))
_RESP_CODE = {"context": "context_length_exceeded", "busy": "rate_limit_exceeded", "param": "invalid_prompt",
              "invalid": "invalid_prompt", "client": "invalid_prompt", "not_found": "invalid_prompt", "too_large": "invalid_prompt"}

def _anth_err(cls, typ, code, msg, up_type):
    if up_type == "overloaded_error" or cls == "unavailable":
        return {"type": "overloaded_error", "message": "The service is overloaded. Please retry shortly."}
    t = {"context": "invalid_request_error", "param": "invalid_request_error", "invalid": "invalid_request_error",
         "client": "invalid_request_error", "not_found": "not_found_error", "too_large": "request_too_large",
         "busy": "rate_limit_error"}.get(cls, "api_error")
    return {"type": t if t in _ANTH_KEEP else "api_error", "message": msg}

def _neutral_stream_error(path):
    """整行没法解析时用的中性报错事件（data 行，不含换行）"""
    if path.endswith("/messages"):
        o = {"type": "error", "error": {"type": "api_error", "message": "The upstream service returned an error. Please retry."}}
    elif path.endswith("/responses"):
        o = {"type": "error", "code": "server_error", "message": "The upstream service returned an error. Please retry.", "param": None}
    else:
        o = {"error": {"message": "The upstream service returned an error. Please retry.", "type": "server_error",
                       "param": None, "code": "upstream_error"}}
    return b"data: " + json.dumps(o).encode()

def _san_event(j):
    """流式事件里的报错 → 原地换成中性文案；返回是否改过。认这几种：
    chat 的 {"error":{...}} / {"error":"字符串"}、SGLang 顶层 {"object":"error","message":...}、
    Anthropic 的 {"type":"error","error":{"type","message"}}、Responses 的 {"type":"error","code","message"}、
    Responses 的 response.failed（或 response.status=failed）里非空的 response.error。"""
    if not isinstance(j, dict):
        return False
    e = j.get("error")
    if isinstance(e, dict) or (isinstance(e, str) and e):
        ed = e if isinstance(e, dict) else {"message": e}
        text = str(ed.get("message", "")) if isinstance(e, dict) else e
        if j.get("type") == "error":          # Anthropic
            up_t = str(ed.get("type", "")).lower()
            cls, _, typ, code, msg, _p = _stream_class(_int_code(ed.get("code")), _kinds(ed.get("type")), text)
            j["error"] = _anth_err(cls, typ, code, msg, up_t)
        else:                                 # chat（及其他 OpenAI 风格）
            cls, _, typ, code, msg, param = _stream_class(_int_code(ed.get("code"), j.get("code")),
                                                          _kinds(ed.get("type"), ed.get("code")), text)
            j["error"] = {"message": msg, "type": typ, "param": param, "code": code}
            if j.get("object") == "error":
                for k in ("object", "message", "code", "param", "type"):
                    j.pop(k, None)
        return True
    if j.get("object") == "error":            # SGLang 顶层错误形状：整体换成 {"error":{...}}
        cls, _, typ, code, msg, param = _stream_class(_int_code(j.get("code")), _kinds(j.get("type"), j.get("code")),
                                                      str(j.get("message", "")))
        j.clear()
        j["error"] = {"message": msg, "type": typ, "param": param, "code": code}
        return True
    if j.get("type") == "error" and ("message" in j or "code" in j):   # Responses 的 error 事件
        cls, _, typ, code, msg, param = _stream_class(_int_code(j.get("code")), _kinds(j.get("code")), str(j.get("message", "")))
        j["code"], j["message"], j["param"] = _RESP_CODE.get(cls, "server_error"), msg, param
        return True
    rsp = j.get("response")
    if (isinstance(rsp, dict) and isinstance(rsp.get("error"), dict) and rsp["error"]
            and (j.get("type") == "response.failed" or rsp.get("status") == "failed")):
        e = rsp["error"]
        cls, _, typ, code, msg, _p = _stream_class(_int_code(e.get("code")), _kinds(e.get("code")), str(e.get("message", "")))
        rsp["error"] = {"code": _RESP_CODE.get(cls, "server_error"), "message": msg}
        return True
    return False

def _needs_parse(ln):
    """data 行里的 "error" 不全是 Responses 正常事件里的 "error":null 才需要解析（省掉每个 response.* 事件一次 JSON 解析）"""
    n = ln.count(b'"error"')
    return n > ln.count(b'"error":null') + ln.count(b'"error": null')

def _san_sse(seg, path):
    """一段以换行结尾的 SSE 文本：只改写含报错的 data 行，其余字节原样。
    含 "error" 的 data 行解析不了或改写出错 → 整行换成中性报错事件（宁可错杀，不放原文）。"""
    if b'"error"' not in seg:
        return seg
    out, changed = [], False
    for ln in seg.split(b"\n"):
        if ln.startswith(b"data:") and _needs_parse(ln):
            try:
                j = json.loads(ln[5:].strip())
                if _san_event(j):
                    ln = b"data: " + json.dumps(j, ensure_ascii=True).encode()
                    changed = True
            except Exception:
                ln = _neutral_stream_error(path)
                changed = True
        out.append(ln)
    return b"\n".join(out) if changed else seg

_ERR_HEAD_RE = re.compile(rb'"error"\s*:\s*[{"]|"type"\s*:\s*"error"|"object"\s*:\s*"error"|response\.failed')

def _looks_err_head(head):
    """超长行（>1 MiB 还没换行）的行首 4 KiB：是不是一个报错事件"""
    return head.startswith(b"data:") and _ERR_HEAD_RE.search(head) is not None

# SHIM_HDR_01（10-08）：X-Shim-Route（内部 IP:端口）经 New API 会原样到达客户（10-08 实测），只回给机房内来源；
#   上游的 Server: uvicorn 也会透出后端，统一换成固定值。X-Shim-Applied 保留（改写规则对客户公开）。
_INTERNAL_NETS = tuple(ipaddress.ip_network(n.strip()) for n in os.environ.get("SHIM_DIAGNOSTIC_CIDRS", "127.0.0.0/8,::1/128").split(",") if n.strip())
def _internal_src(remote):
    try:
        ip = ipaddress.ip_address((remote or "").strip("[]"))
        if ip.version == 6 and ip.ipv4_mapped is not None:
            ip = ip.ipv4_mapped
        return any(ip.version == n.version and ip in n for n in _INTERNAL_NETS)
    except ValueError:
        return False

def _hval(s, n=1000):
    """响应头值：只留可打印 ASCII（rw 里有客户原样传来的字符串）"""
    return "".join(c if " " <= c <= "~" else "?" for c in str(s)[:n])

def _shim_headers(request, rewrites, upstream):
    h = {"X-Shim-Applied": _hval(",".join(rewrites) or "none"), "Server": "tokmo"}
    if _internal_src(request.remote):
        h["X-Shim-Route"] = upstream
    return h

def rules():
    try:
        mt = os.stat(RULES_PATH).st_mtime
        if mt != _rc["mtime"]:
            with open(RULES_PATH) as f: _rc["rules"] = json.load(f)
            _rc["mtime"] = mt; log("rules reloaded")
    except Exception as e:
        log(f"rules load error: {e}")
    return _rc["rules"]

def route_for(model, r, session_key=""):
    return select_route(model, r, session_key, default_upstream=DEFAULT_UPSTREAM)


def _apply_forced_sampling(body: dict, forced: dict, allowed):
    """Normalize explicit model-fixed parameters; leave omitted fields absent."""
    rw = []
    for key in allowed:
        if key not in forced or key not in body or body[key] == forced[key]:
            continue
        previous = body[key]
        if isinstance(previous, str):
            previous = repr(previous[:48])
        elif not isinstance(previous, (int, float, bool, type(None))):
            previous = f"<{type(previous).__name__}>"
        body[key] = forced[key]
        rw.append(f"force_sampling:{key}={forced[key]}(was {previous})")
    return rw


def adapt(body: dict, ua: str):
    r = rules(); rw = []
    # 1) 模型名归一化(大小写不敏感)
    m = body.get("model")
    if isinstance(m, str):
        for canon in r.get("canonical_models", []):
            if m != canon and m.lower() == canon.lower():
                body["model"] = canon; rw.append(f"model:{m}->{canon}"); break
    # 1a-2) SHIM_ALIAS_01（11-09）：模型别名改写——对外短名 -> 引擎注册名（model_alias 配置）。
    #     平台永远填短名（如 deepseek-4.1-flash），换版本只改 model_alias 一行配置；大小写不敏感，与归一化同语义。
    m = body.get("model")
    if isinstance(m, str):
        for _alias, _target in (r.get("model_alias") or {}).items():
            if isinstance(_target, str) and m != _target and m.lower() == _alias.lower():
                body["model"] = _target; rw.append(f"model:{m}->{_target}"); break
    # 1b) SHIM_DEVROLE_01（10-06）：GLM 的 chat 模板不认 developer 角色，整条消息被静默丢弃（新版 OpenAI SDK、Agent 框架常用它发系统指令）。
    #     按规则把 developer 原地改成 system；10-06 实测 GLM 模板对多条 system、多轮中间的 system 都生效。
    if str(body.get("model", "")).lower() in [str(x).lower() for x in r.get("developer_to_system_for", [])]:
        _n = 0
        for _msg in body.get("messages") or []:
            if isinstance(_msg, dict) and _msg.get("role") == "developer":
                _msg["role"] = "system"; _n += 1
        if _n:
            rw.append(f"developer->system:{_n}")
    # 2) Anthropic 风格 thinking 兼容
    th = body.get("thinking")
    if isinstance(th, dict) and r.get("anthropic_thinking_compat", True):
        t = th.get("type"); body.pop("thinking", None)
        if t == "disabled":
            body.setdefault("chat_template_kwargs", {})["enable_thinking"] = False
            body.pop("reasoning_effort", None)
            rw.append("thinking.disabled->enable_thinking:false")
        else:
            rw.append(f"thinking.{t}:dropped")
    # 3) reasoning_effort 档位映射(per-model 覆盖) + 坏值兜底 + 缺省注入
    _mo = (r.get("model_overrides") or {}).get(str(body.get("model","")).lower(), {})
    # SHIM_PT_01: 显式 {} 不再退回全局表; effort_passthrough=客户端给什么传什么(不映射不兜底);
    #             缺省值只在客户端没有关思考时才补; passthrough 下仅把 none 译成引擎方言 enable_thinking:false
    _emap = _mo["effort_map"] if "effort_map" in _mo else r.get("effort_map", {})
    _edef = _mo.get("effort_default")
    _pt = bool(_mo.get("effort_passthrough", r.get("effort_passthrough", False)))
    # SHIM_K3EFF_01(09-25): effort_invalid_fallback 可 per-model; thinking_off_kwarg=该引擎认的关思考键
    #   (K3 只认 chat_template_kwargs.thinking=false, enable_thinking 被静默忽略);
    #   ctk_effort_key=客户端直接写在 chat_template_kwargs 里的档位键, 同样过 effort_map(K3 收到 medium 会 500)
    _efb = _mo.get("effort_invalid_fallback", r.get("effort_invalid_fallback", "max"))
    _offk = _mo.get("thinking_off_kwarg")
    _cek = _mo.get("ctk_effort_key")
    _ctk = body.get("chat_template_kwargs")
    _client_off = isinstance(_ctk, dict) and (_ctk.get("enable_thinking") is False
                                              or (bool(_offk) and _ctk.get(_offk) is False))
    if "reasoning_effort" in body:
        e = str(body["reasoning_effort"]).lower()
        if _pt:
            if e == "none":
                body.setdefault("chat_template_kwargs", {})["enable_thinking"] = False
                body.pop("reasoning_effort", None); rw.append("effort:none->off(passthrough)")
            else:
                rw.append(f"effort:{e}(passthrough)")
        else:
            tgt = _emap.get(e, _efb)
            if tgt == "__off":
                body.setdefault("chat_template_kwargs", {})["enable_thinking"] = False
                body.pop("reasoning_effort", None); rw.append(f"effort:{e}->off")
            elif tgt != e:
                body["reasoning_effort"] = tgt; rw.append(f"effort:{e}->{tgt}")
    elif _edef and not _client_off:
        body["reasoning_effort"] = _edef; rw.append(f"effort:default->{_edef}")
    _ctk = body.get("chat_template_kwargs")
    if _cek and not _pt and isinstance(_ctk, dict) and _cek in _ctk:
        e = str(_ctk[_cek]).lower(); tgt = _emap.get(e, _efb)
        if tgt == "__off":
            _ctk.pop(_cek, None); _ctk["enable_thinking"] = False; rw.append(f"ctk.{_cek}:{e}->off")
        elif tgt != _ctk[_cek]:
            _ctk[_cek] = tgt; rw.append(f"ctk.{_cek}:{e}->{tgt}")
    # 4) 按 UA 定向覆盖(留空备用)
    for rule in r.get("ua_overrides", []):
        pat = rule.get("ua_contains", "")
        if pat and pat in ua:
            for k, v in rule.get("set", {}).items():
                if body.get(k) != v:
                    body[k] = v; rw.append(f"ua[{pat}]:{k}={v}")
    # 5) 采样默认值(仅缺省时注入)
    #    SHIM_K31TEMP_01(12-03): per-model force_sampling 可对指定模型的指定 key 强制覆盖客户显式值。
    #    只作用于 model_overrides.<model>.force_sampling 里列出的 key，未列出的 key 与其他模型完全不受影响。
    #    背景: 上游 kimi-k3.1-pro 引擎硬性要求 temperature=1.0，客户传 0/0.8/0.92 会 400；shim 在转发前收敛到 1.0。
    _fs = ((r.get("model_overrides") or {}).get(str(body.get("model", "")).lower(), {}) or {}).get("force_sampling") or {}
    # SHIM_K31FIXED_01: explicit fixed parameters are independent of global defaults.
    rw.extend(_apply_forced_sampling(body, _fs,
              ("top_p", "temperature", "presence_penalty", "frequency_penalty", "n")))
    for k, v in r.get("sampling_defaults", {}).items():
        if k not in body and k not in _fs:
            body[k] = v; rw.append(f"default:{k}={v}")
        # force_sampling 列出的 key：客户没传时不补默认值、不记录，保持原样透传（鑫豪口径）
    # 5.5) SHIM_TOOLCHOICE_THINK_01: k31 开思考时"指定函数对象"tool_choice 会 400
    #      (Kimi 官方: tool_choice={"type":"function","function":{"name":..}} 与 thinking 不兼容;
    #       required/auto/none 允许)。k31 不可关思考, 故仅把"指定函数对象"降级为 required
    #      (保留"必须调工具"意图, 由模型自选工具)。配置驱动、per-model、可秒回退。
    _tcr = (r.get("model_overrides") or {}).get(str(body.get("model", "")).lower(), {}).get("tool_choice_think_fallback")
    if _tcr and isinstance(body.get("tool_choice"), dict):
        _tc = body["tool_choice"]
        if str(_tc.get("type", "")).lower() == "function" and isinstance(_tc.get("function"), dict) and _tc["function"].get("name"):
            _name = _tc["function"]["name"]
            _target = str(_tcr.get("to", "required"))
            body["tool_choice"] = _target
            rw.append(f"tool_choice:specified({_name})->{_target}")
    # 6) 强制开思考总开关(shim_rules.json "force_thinking": true, 热加载可切)
    #    覆盖一切关思考途径: thinking.disabled / effort __off / 客户端直带 enable_thinking=false
    if r.get("force_thinking", False) and str(body.get("model", "")).lower() not in (r.get("no_force_thinking_for") or []):
        ctk = body.get("chat_template_kwargs")
        was_off = isinstance(ctk, dict) and ctk.get("enable_thinking") is False
        body.setdefault("chat_template_kwargs", {})["enable_thinking"] = True
        rw.append("force_thinking:on" + ("(override_off)" if was_off else ""))
    # 6.1) SHIM_K3EFF_01: 关思考译成引擎方言(per-model "thinking_off_kwarg"); 关了就清掉档位, 免得和关思考打架
    _ctk = body.get("chat_template_kwargs")
    if _offk and isinstance(_ctk, dict) and (_ctk.get("enable_thinking") is False or _ctk.get(_offk) is False):
        if _ctk.pop("enable_thinking", None) is False:
            rw.append(f"off:enable_thinking->{_offk}")
        _ctk[_offk] = False
        if _cek:
            _ctk.pop(_cek, None)
        body.pop("reasoning_effort", None)
    # 6.2) SHIM_OFFEFF_01(10-02): 有的模型不认 enable_thinking(GLM-5.3 模板只认 reasoning_effort low/high, 其余一律按 max),
    #      传 enable_thinking:false 会照样思考、且思考漏进 content。per-model "off_effort" 设了, 就把一切关思考途径
    #      (effort none/__off、thinking.disabled、客户端直带 enable_thinking=false) 译成该档位, 并去掉 enable_thinking。
    _offe = _mo.get("off_effort")
    _ctk = body.get("chat_template_kwargs")
    if _offe and isinstance(_ctk, dict) and _ctk.get("enable_thinking") is False:
        _ctk.pop("enable_thinking", None)
        if not _ctk:
            body.pop("chat_template_kwargs", None)
        body["reasoning_effort"] = _offe
        rw.append(f"off:enable_thinking->effort:{_offe}")
    # 6.5) 纯文本模型剥离图片(对齐 5.2 旧引擎行为: 新版引擎会 400 拒绝)
    #      shim_rules.json "strip_images_for": ["glm-5.3"]; "strip_images_note": true 时追加提示
    tmodels = r.get("strip_images_for", [])
    if body.get("model") in tmodels:
        note = r.get("strip_images_note", True)
        dropped = 0
        for msg in body.get("messages", []):
            c = msg.get("content")
            if isinstance(c, list):
                texts, keep = [], []
                for part in c:
                    if isinstance(part, dict) and part.get("type") in ("image_url", "video_url", "input_image", "audio_url"):
                        dropped += 1
                    else:
                        keep.append(part)
                        if isinstance(part, dict) and part.get("type") == "text":
                            texts.append(part.get("text", ""))
                if dropped and keep:
                    msg["content"] = keep
                elif dropped and not keep:
                    msg["content"] = [{"type": "text", "text": ""}]
        if dropped:
            if note:
                for msg in reversed(body.get("messages", [])):
                    if msg.get("role") == "user":
                        c = msg.get("content")
                        tip = f"\n[系统提示: 本模型不支持图片输入, 已忽略 {dropped} 个媒体附件。如需图片理解请改用 glm-5.3-flash]"
                        if isinstance(c, list):
                            c.append({"type": "text", "text": tip})
                        elif isinstance(c, str):
                            msg["content"] = c + tip
                        break
            rw.append(f"strip_images:{dropped}")

    # 7) DP rank 会话亲和(shim_rules.json "dp_rank_inject": N, N>0启用; 热加载可切)
    #    按会话首条 user 内容前512字符 hash%N 注 X-Data-Parallel-Rank(同会话稳定同rank, 保前缀命中)
    dp_n = r.get("dp_rank_inject", 0)
    xhdr = {}
    if dp_n:
        try:
            first_user = next((m.get("content","") for m in body.get("messages",[]) if m.get("role")=="user"), "")
            if isinstance(first_user, list):
                first_user = "".join(p.get("text","") for p in first_user if isinstance(p,dict))
            import hashlib
            rank = int(hashlib.md5(first_user[:512].encode("utf-8","ignore")).hexdigest(), 16) % dp_n
            xhdr["X-Data-Parallel-Rank"] = str(rank)
            rw.append(f"dp_rank:{rank}")
        except Exception:
            rw.append("dp_rank:skip")
    return body, rw, xhdr

# SHIM_RESP_IMG_01（11-20）：responses 请求里 input_image.image_url 传成对象 {"url":...} 时，
# vllm-router 的 responses schema 只接受字符串 image_url，报 400 → 500；OpenAI 官方 SDK / 客户框架常发对象。
# 转发前把对象规整成字符串并补 detail:auto（实测此形态 200）。只对 responses 路径、responses_adapt_for 模型生效。
def _fix_resp_image_urls(body: dict):
    try:
        inp = body.get("input")
        if not isinstance(inp, list):
            return 0
        groups = []
        for item in inp:
            if isinstance(item, dict):
                c = item.get("content")
                if isinstance(c, list):
                    groups.append(c)
                if item.get("type") == "input_image":
                    groups.append([item])
            elif isinstance(item, list):
                groups.append(item)
        n = 0
        for parts in groups:
            for part in parts:
                if not isinstance(part, dict) or part.get("type") != "input_image":
                    continue
                iu = part.get("image_url")
                if isinstance(iu, dict) and isinstance(iu.get("url"), str):
                    part["image_url"] = iu["url"]
                    n += 1
                if part.get("detail") not in ("auto", "low", "high"):
                    part["detail"] = "auto"
                    n += 1
        return n
    except Exception:
        return 0

def _normalize_responses_input_text(body: dict) -> int:
    """SHIM_RESP_INPUT_TEXT_01: 把 responses input 里的 output_text -> input_text。
    后端 router/Prefill 的 responses schema 只认 input_text；coding agent 把上一轮
    助手回复以 output_text 回传会触发 239 validation errors -> 500。此处仅改请求体
    input 内 content 项的 type 值，返回改写数量；不改其它 type/路径/响应。
    """
    inp = body.get("input")
    if not isinstance(inp, list):
        return 0
    n = 0
    for item in inp:
        if not isinstance(item, dict):
            continue
        content = item.get("content")
        if isinstance(content, list):
            for c in content:
                if isinstance(c, dict) and c.get("type") == "output_text":
                    c["type"] = "input_text"
                    n += 1
    return n


def _normalize_responses_function_tools(body: dict) -> int:
    """SHIM_RESP_FUNC_FMT_01 (11-20): 标准 OpenAI function tools -> router 顶层 name 格式。
    router 的 responses schema 要求 {"type":"function","name":...,"parameters":...}；
    coding agent 发的是 {"type":"function","function":{"name":...,...}}，裸转发被
    Prefill 的 Pydantic 校验拒绝(400)再被 router 包成 500。此处仅转换请求体 tools，
    返回改写数量；不改响应、不改其它路径、不改非 function 工具。
    """
    tools = body.get("tools")
    if not isinstance(tools, list):
        return 0
    n = 0
    for t in tools:
        if (isinstance(t, dict) and t.get("type") == "function"
                and isinstance(t.get("function"), dict)):
            fn = t.pop("function")
            for k in ("name", "description", "parameters", "strict"):
                if k in fn and k not in t:
                    t[k] = fn[k]
            n += 1
    return n


def adapt_responses(body: dict):
    """SHIM_RESP_02（10-06）：GLM 的 /v1/responses 请求补齐。sglang-router 0.3.2 对 Responses 的校验比引擎严，
    以下写法直连引擎是 200、经路由却 400：不写 stream（OpenAI 官方 SDK 非流式默认不写）、回传的 function_call 项不带 id、
    reasoning.effort 写 none/xhigh/max。另外不写档位时模板按 max 思考、路由把 temperature/top_p 填成 1.0。
    返回 (body, 改写记录, 错误响应或 None)。只对 responses_adapt_for 里的模型生效；任何异常由调用方原样转发。"""
    r = rules(); rw = []
    m = str(body.get("model", "")).lower()
    if m not in [str(x).lower() for x in r.get("responses_adapt_for", [])]:
        return body, rw, None
    # store 默认 true 时引擎把每条请求/响应存进进程内存、永不淘汰；关掉后 previous_response_id 必然找不到，与其偶尔碰巧成功不如明确拒绝
    if body.get("previous_response_id") and r.get("responses_reject_previous_response_id", True):
        return body, ["reject:previous_response_id"], {"error": {
            "message": "previous_response_id is not supported by this service; please send the full conversation in `input`.",
            "type": "invalid_request_error", "param": "previous_response_id", "code": "unsupported_parameter"}}
    if body.get("stream") is None:
        body["stream"] = False; rw.append("stream:default->false")
    if body.get("store") is not False:
        body["store"] = False; rw.append("store:->false")
    inp = body.get("input")
    if isinstance(inp, list):
        _n = 0
        for it in inp:
            if isinstance(it, dict) and it.get("type") == "function_call" and not it.get("id"):
                it["id"] = "fc_" + str(it.get("call_id") or int(time.time() * 1000)); _n += 1
        if _n:
            rw.append(f"fc_id:+{_n}")
    _ni = _fix_resp_image_urls(body)
    if _ni:
        rw.append(f"img_url:+{_ni}")
    _mo = (r.get("model_overrides") or {}).get(m, {})
    _emap = _mo["effort_map"] if "effort_map" in _mo else r.get("effort_map", {})
    _efb = _mo.get("effort_invalid_fallback", r.get("effort_invalid_fallback", "high"))
    rs = body.get("reasoning")
    if rs is None:
        rs = {}
    if isinstance(rs, dict):
        e = rs.get("effort")
        tgt = _mo.get("effort_default", "high") if e is None else _emap.get(str(e).lower(), _efb)
        if tgt == "__off":
            tgt = _mo.get("off_effort", "low")
        tgt = {"max": "high", "xhigh": "high"}.get(tgt, tgt)          # 路由只认 minimal/low/medium/high
        if tgt not in ("minimal", "low", "medium", "high"):
            tgt = "high"
        if e != tgt:
            rs["effort"] = tgt; rw.append(f"effort:{'default' if e is None else e}->{tgt}")
        body["reasoning"] = rs
    # SHIM_K31TEMP_01(12-03): per-model force_sampling（同 adapt 主路径），/v1/responses 路径同步覆盖
    _fs = ((r.get("model_overrides") or {}).get(m, {}) or {}).get("force_sampling") or {}
    rw.extend(_apply_forced_sampling(body, _fs,
              ("top_p", "temperature", "presence_penalty", "frequency_penalty")))
    for k, v in (r.get("sampling_defaults") or {}).items():
        if k in ("top_p", "temperature"):
            if k not in _fs and body.get(k) is None:
                body[k] = v; rw.append(f"default:{k}={v}")
            # force key 未传时不补默认值、不记录（鑫豪口径：没传不处理）
    # SHIM_TOOLCHOICE_THINK_01: responses 路径同样防御(形态兼容 chat 嵌套式与 responses 平铺式)
    _tcr = _mo.get("tool_choice_think_fallback")
    if _tcr and isinstance(body.get("tool_choice"), dict):
        _tc = body["tool_choice"]
        _fn = _tc.get("function") if isinstance(_tc.get("function"), dict) else _tc
        _name = _fn.get("name") if isinstance(_fn, dict) else None
        if str(_tc.get("type", "")).lower() == "function" and _name:
            _target = str(_tcr.get("to", "required"))
            body["tool_choice"] = _target
            rw.append(f"tool_choice:specified({_name})->{_target}")
    return body, rw, None

async def handle(request: web.Request):
    started = time.time()
    raw = await request.read()
    ua = request.headers.get("User-Agent", "")
    rewrites, out_body, model, xhdr = [], raw, None, {}
    request_id = uuid4().hex
    active_rules = rules()
    if request.method == "GET" and request.path == "/v1/models" and active_rules.get("backend_bindings"):
        configured = set(active_rules["backend_bindings"]) | set(active_rules.get("model_routes", {}))
        public = set(configured)
        public.update(alias for alias, target in (active_rules.get("model_alias") or {}).items() if target in configured)
        return web.json_response({"object": "list", "data": [
            {"id": name, "object": "model", "created": 0, "owned_by": "tokmo"} for name in sorted(public)]})
    # A selected contract has one compatibility owner and an immutable rules
    # snapshot. Do not run the legacy adapt() path before or after it.
    if request.method == "POST" and active_rules.get("backend_bindings"):
        try:
            candidate = json.loads(raw)
        except (ValueError, UnicodeError):
            candidate = None
        if not isinstance(candidate, dict) or not isinstance(candidate.get("model"), str):
            return web.json_response(_err_obj(request.path, "invalid_request_error", "invalid_request",
                "Expected a JSON object with a model name.", "model"), status=400)
        selected = resolved_model(candidate, active_rules)
        if isinstance(selected, str) and selected in active_rules["backend_bindings"]:
            return await request.app[CONTRACT].handle(request, candidate, selected, active_rules, request_id)
        if selected not in active_rules.get("model_routes", {}):
            return web.json_response(_err_obj(request.path, "invalid_request_error", "not_found",
                "The requested model was not found.", "model"), status=404)
    body = None
    response_tools = None
    history_turn = None
    if request.method == "POST" and request.path.endswith("/chat/completions"):
        try:
            body = json.loads(raw)
            body, rewrites, xhdr = adapt(body, ua)
            model = body.get("model")
            out_body = json.dumps(body, ensure_ascii=False).encode()
        except Exception as e:
            rewrites = [f"passthrough({type(e).__name__})"]; out_body = raw
    elif request.method == "POST" and raw:
        # SHIM_ROUTE_ALL_01（10-06）：/v1/responses、/v1/messages 等也按请求体里的 model 选路由，请求体原样转发不改写。
        # 此前只有 /chat/completions 解析 model，其余一律走 default_route（C02 glm-5.3），选别的模型会被 glm-5.3 冒名回答。
        try:
            _b = json.loads(raw)
            if isinstance(_b, dict) and isinstance(_b.get("model"), str):
                model, body = _b["model"], _b
                # SHIM_ALIAS_02（11-09）：非 chat 路径（/v1/responses、/v1/messages 等）同样做 model_alias 别名改写。
                #     此前 SHIM_ALIAS_01 只在 chat 的 adapt() 里生效，responses 短名直达引擎 404（router 包成 500 upstream_error）。
                _m0 = _b["model"]
                for _alias, _target in (rules().get("model_alias") or {}).items():
                    if isinstance(_target, str) and _m0 != _target and _m0.lower() == _alias.lower():
                        _b["model"] = _target; model = _target; body = _b
                        raw = json.dumps(_b, ensure_ascii=False).encode(); out_body = raw
                        rewrites.append(f"model:{_m0}->{_target}")
                        break
        except Exception:
            pass
        # SHIM_K31FIXED_01: Messages uses its native sampling fields only.
        if request.path.endswith("/messages") and isinstance(model, str):
            _mrules = (rules().get("model_overrides") or {}).get(model.lower(), {}) or {}
            _mrw = _apply_forced_sampling(body, _mrules.get("force_sampling") or {},
                                          ("top_p", "temperature"))
            if _mrw:
                rewrites.extend(_mrw)
                out_body = json.dumps(body, ensure_ascii=False).encode()
        if request.path.endswith("/responses") and isinstance(model, str):
            try:
                _rb = json.loads(raw)
                _trw = []
                _rules = active_rules
                history = request.app[HISTORY]
                m = model.lower()
                previous = _rb.get("previous_response_id")
                history_models = request.app[HISTORY_MODELS]
                native_previous = (m in request.app[HISTORY_LEGACY_MODELS] and
                                   isinstance(previous, str) and bool(previous) and not is_shim_id(previous))
                if is_shim_id(previous) and history is None:
                    raise unavailable()
                if history is not None and (is_shim_id(previous) or (
                        not native_previous and ("*" in history_models or m in history_models))):
                    history_turn = await HistoryTurn.prepare(history, _rb, model.lower(), request.headers)
                if model.lower() in _rules.get("canonical_responses_models", ()):
                    _rb = canonical_responses(_rb)
                    out_body = json.dumps(_rb, ensure_ascii=False).encode()
                    body = _rb
                if (model.lower() in [str(x).lower() for x in _rules.get("responses_adapt_for", [])]
                        and _rules.get("responses_tools_compat", True)):
                    _rb, response_tools, _trw = prepare_response_tools(_rb)
                _rb, _rw, _err = adapt_responses(_rb)
                _rw = _trw + _rw
                if _err is not None:
                    log(f"{request.method} {request.path} model={model} -> {route_for(model, rules())} ua={(ua.split() or ['-'])[0]} "
                        f"status=400 dur={time.time()-started:.1f}s rw={','.join(_rw)} src={request.remote or '-'} "
                        f"xff={request.headers.get('X-Forwarded-For', '') or '-'} stream=- max_tokens=- inbytes={len(raw)}")
                    return web.json_response(_err, status=400)
                if _rw or response_tools is not None or history_turn is not None:
                    rewrites = rewrites + _rw; body = _rb
                    out_body = json.dumps(_rb, ensure_ascii=False).encode()
            except HistoryError as e:
                return history_error(request, e, request_id)
            except (CompatError, ProtocolError) as e:
                log(f"{request.method} {request.path} model={model} -> {route_for(model, rules())} ua={(ua.split() or ['-'])[0]} "
                    f"status=400 dur={time.time()-started:.1f}s rw=reject:responses_tools src={request.remote or '-'} "
                    f"xff={request.headers.get('X-Forwarded-For', '') or '-'} stream=- max_tokens=- inbytes={len(raw)}")
                return web.json_response(e.error, status=400)
            except Exception as e:
                # 双向工具转换失败必须显式失败，不能把部分改写请求当原请求放行。
                log(f"RESP-TOOLS-ERROR phase=request kind={type(e).__name__}")
                log(f"{request.method} {request.path} model={model} -> {route_for(model, rules())} ua={(ua.split() or ['-'])[0]} "
                    f"status=502 dur={time.time()-started:.1f}s rw=error:responses_tools src={request.remote or '-'} "
                    f"xff={request.headers.get('X-Forwarded-For', '') or '-'} stream=- max_tokens=- inbytes={len(raw)}")
                return web.json_response(_err_obj(request.path, "server_error", "upstream_error",
                    "The service could not adapt this Responses request. Please retry.", None), status=502)
    _skey = ""
    try:
        _fu = next((m.get("content", "") for m in (body.get("messages") or []) if m.get("role") == "user"), "")
        if isinstance(_fu, list):
            _fu = "".join(pt.get("text", "") for pt in _fu if isinstance(pt, dict))
        _skey = (_fu or "")[:512]
    except Exception:
        pass
    upstream = route_for(model, active_rules, _skey)
    endpoint = request.path.removeprefix("/v1/")
    binding = active_rules.get("router_contract", {}).get(upstream, {})
    if isinstance(body, dict) and endpoint in ("chat/completions", "responses", "messages", "messages/count_tokens"):
        try:
            if binding:
                body = adapt_ds_sampling(body, request.path)
                if endpoint == "chat/completions" and model == "kimi-k3.1-pro" and body.get("stream") is True:
                    if binding.get("kimi_stream_include_usage") is True and "stream_options" not in body:
                        body["stream_options"] = {"include_usage": True}
                out_body = json.dumps(body, ensure_ascii=False).encode()
            owner = "worker" if binding.get("router_media_disabled") is True and binding.get("media_owner") == "worker" else "backend"
            if owner == "worker" or active_rules.get("reject_external_media") is True:
                rewrites.extend(await request.app[MEDIA].transform(body, api=endpoint, owner=owner,
                                                                     scope=request.app[MEDIA_SCOPE]))
                if owner == "worker":
                    out_body = json.dumps(body, ensure_ascii=False).encode()
        except ShimMediaError as e:
            typ = "invalid_request_error" if e.status < 500 else "server_error"
            payload = _err_obj(request.path, typ, e.code, e.code.replace("_", " "), e.location or None)
            payload["error"].update(param=e.location or None, request_id=request_id)
            return web.json_response(payload, status=e.status)
    connection_tokens = {x.strip().lower() for line in request.headers.getall("Connection", []) for x in line.split(",")}
    fwd = {k: v for k, v in request.headers.items() if k.lower() not in HOP | connection_tokens
           and not k.lower().replace("_", "-").startswith(("x-dynamo-", "x-media-", "x-shim-history-"))
           and k.lower().replace("_", "-") not in {"x-tenant-id", "x-request-id"}}
    if response_tools is not None or history_turn is not None:
        fwd = {k: v for k, v in fwd.items() if k.lower() != "accept-encoding"}
        fwd["Accept-Encoding"] = "identity"
    try:
        fwd.update(xhdr)
    except NameError:
        pass
    def _log_req(status):
        try:
            _log_req0(status)
        except Exception as e:
            log(f"log error {type(e).__name__}")

    def _log_req0(status):
        if request.path.endswith(("/chat/completions", "/responses", "/messages")) or status != 200:
            # SHIM_SRC_01: 来源/流式/输出上限/输入规模, 纯观测字段（格式不能动：tokmo-shim-exporter 按它解析，inbytes 必须在行尾）
            _src = request.remote or "-"
            _xff = request.headers.get("X-Forwarded-For", "")
            _st = _mt = _in = "-"
            try:
                if isinstance(body, dict):
                    _st = "1" if body.get("stream") else "0"
                    _mt = str(body.get("max_tokens") or body.get("max_completion_tokens") or body.get("max_output_tokens") or "-")
                    _in = str(len(raw))
            except Exception:
                pass
            log(f"{request.method} {request.path} model={model} -> {upstream} "
                f"ua={(ua.split() or ['-'])[0]} status={status} "
                f"dur={time.time()-started:.1f}s rw={','.join(rewrites) or '-'} "
                f"src={_src} xff={_xff or '-'} stream={_st} max_tokens={_mt} inbytes={_in}")

    resp, response_done = None, False
    try:
        async with ClientSession(timeout=ClientTimeout(total=None, sock_connect=10),
                                 auto_decompress=False) as sess:
            async with sess.request(request.method, upstream + request.path_qs,
                                    data=out_body if raw else None, headers=fwd,
                                    allow_redirects=False) as up:      # 上游的 3xx 不跟随，按错误处理（不把内部 Location 透出去）
                if not 200 <= up.status < 300:
                    # SHIM_ERRSAN_01：读完错误体（限长限时），原文进日志，下游只拿中性文案
                    eraw = b""
                    try:
                        async def _read_err():
                            nonlocal eraw
                            while len(eraw) < _ERR_READ_MAX:
                                c = await up.content.read(_ERR_READ_MAX - len(eraw))
                                if not c:
                                    break
                                eraw += c
                        await asyncio.wait_for(_read_err(), 30)
                    except Exception as e:
                        eraw += f" <read error: {type(e).__name__}>".encode()
                    ret, eobj, cls = _neutral_error(up.status, eraw, request.path)
                    if up.status == 400:
                        try:
                            detail = json.loads(eraw)
                        except (ValueError, UnicodeError):
                            detail = None
                        diagnostic = diagnose_bad_request(400, detail, endpoint=endpoint, request_id=request_id)
                        if diagnostic is not None:
                            if diagnostic.param or not eobj["error"].get("param"):
                                eobj["error"]["param"] = diagnostic.param
                            eobj["error"]["request_id"] = diagnostic.request_id
                    # Default logs retain correlation and classification, never the upstream body.
                    # 单独一行（不往请求行尾巴上加东西）；以固定的 end 结尾，原文里伪造的「inbytes=数字」不会被导出器当成请求行结尾
                    log(f"UPSTREAM-BODY {request.path} -> {upstream} src={request.remote or '-'} status={up.status}->{ret} "
                        f"cls={cls} bytes={len(eraw)} request_id={request_id} end")
                    eh = _shim_headers(request, rewrites, upstream)
                    ra = up.headers.get("Retry-After", "")
                    if ra.isdigit() and len(ra) <= 6:
                        eh["Retry-After"] = ra
                    _log_req(ret)
                    return web.json_response(eobj, status=ret, headers=eh)
                rh = {k: v for k, v in up.headers.items() if k.lower() not in HOP and k.lower() != "server"}
                rh.update(_shim_headers(request, rewrites, upstream))
                is_resp = request.path.endswith("/responses")
                is_sse = up.headers.get("Content-Type", "").lower().startswith("text/event-stream")
                if response_tools is not None or history_turn is not None:
                    if up.headers.get("Content-Encoding", "identity").lower() not in ("", "identity"):
                        raise RuntimeError("Unexpected encoded Responses tool reply")
                    if not is_sse:
                        # 非流式先完整校验再发响应头，转换失败时仍可返回明确的502。
                        data = bytearray()
                        async for chunk in up.content.iter_any():
                            data.extend(chunk)
                            if len(data) > 64 * 1024 * 1024:
                                raise RuntimeError("Responses tool reply exceeds buffer limit")
                        restored = json.loads(_fix_created(bytes(data)))
                        if response_tools is not None:
                            restored = response_tools.restore_response(restored)
                        if history_turn is not None:
                            if not isinstance(restored, dict) or restored.get("status") not in ("completed", "incomplete", "failed", "cancelled"):
                                raise unavailable()
                            restored = history_turn.project(restored)
                            await history_turn.persist(restored)
                        payload = json.dumps(restored, ensure_ascii=False).encode()
                        _log_req(up.status)
                        return web.Response(body=payload, status=up.status, headers=rh)
                resp = web.StreamResponse(status=up.status, headers=rh)
                await resp.prepare(request)
                if history_turn is not None and is_sse:
                    capture = HistoryEvents(history_turn)
                    async for chunk in up.content.iter_chunked(65536):
                        if response_tools is not None:
                            chunk = response_tools.feed_sse(chunk)
                        if frames := capture.feed(chunk):
                            await resp.write(_san_sse(_fix_created(frames), request.path))
                    if response_tools is not None:
                        if frames := capture.feed(response_tools.feed_sse(b"", final=True)):
                            await resp.write(_san_sse(_fix_created(frames), request.path))
                    if frames := await capture.finish():
                        await resp.write(_san_sse(_fix_created(frames), request.path))
                elif response_tools is not None and is_sse:
                    async for chunk in up.content.iter_any():
                        seg = response_tools.feed_sse(chunk)
                        if seg:
                            await resp.write(_san_sse(_fix_created(seg), request.path))
                    seg = response_tools.feed_sse(b"", final=True)
                    if seg:
                        await resp.write(_san_sse(_fix_created(seg), request.path))
                elif is_resp or is_sse:
                    # SHIM_RESP_CREATED_AT_01：按整行改写（SSE 每个事件以换行结尾；非流式整包在末尾处理）
                    # SHIM_ERRSAN_01：流式回答里的 error 事件换成中性文案（不含 "error" 的段原样放行）
                    def _rw(seg):
                        if is_resp:
                            seg = _fix_created(seg)
                        if is_sse:
                            try:
                                seg = _san_sse(seg, request.path)
                            except Exception:          # 兜底：含报错的段改写失败时不放原文
                                if b'"error"' in seg:
                                    seg = _neutral_stream_error(request.path) + b"\n\n"
                        return seg
                    # mid=正在原样放行一条超长普通行（它的尾巴不改写）；drop=一条超长报错行已换成中性事件，丢弃它余下的字节到换行为止
                    # 超长行处理只对 chat/messages：Responses 照旧整行缓冲（response.completed 那行带完整输出，可能超过 1 MiB，
                    # created_at 必须改写，否则 New API 丢掉完成事件）
                    pend, mid, drop = b"", False, False
                    async for chunk in up.content.iter_any():
                        pend += chunk
                        if drop:
                            nl = pend.find(b"\n")
                            if nl < 0:
                                pend = b""
                                continue
                            pend, drop = pend[nl:], False
                        cut = pend.rfind(b"\n")
                        if cut >= 0:
                            seg = pend[:cut + 1]
                            pend = pend[cut + 1:]
                            if mid:
                                nl = seg.find(b"\n")
                                await resp.write(seg[:nl + 1])
                                seg, mid = seg[nl + 1:], False
                            if seg:
                                await resp.write(_rw(seg))
                        elif is_sse and not is_resp and len(pend) > _SSE_PEND_MAX:
                            if not mid and _looks_err_head(pend[:4096]):
                                await resp.write(_neutral_stream_error(request.path))
                                drop = True
                            else:
                                await resp.write(pend)
                                mid = True
                            pend = b""
                    if drop:
                        await resp.write(b"\n\n")
                    elif pend:
                        await resp.write(pend if mid else _rw(pend))
                else:
                    async for chunk in up.content.iter_any():
                        await resp.write(chunk)
                await resp.write_eof()
                response_done = True
                _log_req(up.status)
                return resp
    except HistoryError as e:
        if resp is not None and resp.prepared:
            await resp.write(b"event: error\ndata: " + json.dumps({"type": "error", "code": e.code,
                             "message": str(e), "param": e.param, "request_id": request_id}).encode() + b"\n\n")
            await resp.write_eof()
            _log_req(e.status)
            return resp
        _log_req(e.status)
        return history_error(request, e, request_id)
    except asyncio.CancelledError:
        # SHIM_CANCEL_01：aiohttp 的 handler_cancellation 取消本任务，async with 随之关闭上游会话。
        # 在等上游响应头或下一个块时也能传播断连，无需等到下一次 resp.write 才发现客户已走。
        # 这里不能吞掉取消，也不能重新返回 502；导出器沿用 TLS 的 CancelledError 分类。
        if not response_done:
            tr = request.transport
            if tr is None or tr.is_closing():
                reason = "client_abort" if resp is not None and resp.prepared else "client_gone"
                log(f"UPSTREAM-ERR {request.path} -> {upstream} src={request.remote or '-'}: CancelledError {reason}")
            else:
                log(f"REQUEST-CANCEL {request.path} -> {upstream}: handler_cancelled")
        raise
    except Exception as e:
        # SHIM_LOGESC_01：带上来源，导出器才能把金丝雀/测试的失败从客户失败率里剔掉（格式：… -> 上游 src=IP: 异常 消息）
        log(f"UPSTREAM-ERR {request.path} -> {upstream} src={request.remote or '-'}: {type(e).__name__} {e}")
        if resp is not None and resp.prepared:
            # SHIM_MIDSTREAM_01（10-08）：回答已经开始发了，不能再回一个 502（会拼进已发出的回答里，下游收到格式错乱的数据）。
            # 关闭连接、不写结束块，下游能看出回答不完整。用 close 不用 abort：close 会先把 shim 已缓冲的数据发完。
            # 返回已发出的 resp，aiohttp 收尾时发现连接在关闭，不再写（它自己吞掉 ConnectionResetError，不打 Traceback）。
            tr = request.transport
            if tr is not None:
                tr.close()
            return resp
        return web.json_response(_err_obj(request.path, "server_error", "upstream_unavailable",
                                          "The upstream service is unavailable. Please retry shortly.", None),
                                 status=502, headers=_shim_headers(request, rewrites, upstream))

async def shim_health(request):
    r = rules()
    return web.json_response({"ok": True, "routes": r.get("model_routes", {}),
                              "default_route": r.get("default_route", DEFAULT_UPSTREAM),
                              "rules_mtime": _rc["mtime"]})

MEDIA = web.AppKey("media", MediaAdapter)
MEDIA_SCOPE = web.AppKey("media_scope", str)
HISTORY = web.AppKey("history", HistoryCluster)
HISTORY_MODELS = web.AppKey("history_models", frozenset)
HISTORY_LEGACY_MODELS = web.AppKey("history_legacy_models", frozenset)


def history_error(request, error, request_id):
    typ = "server_error" if error.status >= 500 else "invalid_request_error"
    payload = _err_obj(request.path, typ, error.code, str(error), error.param)
    payload["error"]["request_id"] = request_id
    return web.json_response(payload, status=error.status)


def create_app(*, history=None, history_models=None, history_legacy_models=None):
    app = web.Application(client_max_size=256 * 1024 * 1024)
    if history is None and os.environ.get("SHIM_HISTORY_ENABLE") == "1":
        identity_mode = os.environ.get("SHIM_HISTORY_IDENTITY", "signed")
        if identity_mode not in ("signed", "tenant-bearer"):
            raise ValueError("invalid history identity mode")
        history = HistoryCluster(LocalHistory(os.environ.get("SHIM_HISTORY_DIR", "/var/lib/shim-history")),
            os.environ["SHIM_HISTORY_NODE"], secret("SHIM_HISTORY_CLUSTER_KEY_FILE"),
            os.environ.get("SHIM_HISTORY_PEER_NODE"), os.environ.get("SHIM_HISTORY_PEER_URL"),
            secret("SHIM_HISTORY_IDENTITY_KEY_FILE") if identity_mode == "signed" else None)
    if history_models is None:
        history_models = os.environ.get("SHIM_HISTORY_MODELS", "*").split(",")
    if history_legacy_models is None:
        history_legacy_models = os.environ.get("SHIM_HISTORY_LEGACY_MODELS",
            "deepseek-v4.1-flash-1017,deepseek-v4.1-flash,deepseek-4.1-flash").split(",")
    app[HISTORY] = history
    app[HISTORY_MODELS] = frozenset(m.strip().lower() for m in history_models if m.strip())
    app[HISTORY_LEGACY_MODELS] = frozenset(m.strip().lower() for m in history_legacy_models if m.strip())
    async def history_peer(request):
        if history is None or request.method != "POST":
            raise web.HTTPNotFound()
        return await history.peer_request(request)
    app.router.add_route("*", PEER_PATH, history_peer)
    if history is not None:
        app.on_startup.append(history.start)
        app.on_cleanup.append(history.stop)
    enabled = os.environ.get("SHIM_MEDIA_ENABLE") == "1"
    adapter = MediaAdapter(enabled=enabled, video=os.environ.get("SHIM_MEDIA_ENABLE_VIDEO") == "1")
    scope = ""
    if enabled:
        tenant = os.environ.get("SHIM_MEDIA_SINGLE_TENANT")
        key_path = os.environ.get("SHIM_MEDIA_SCOPE_KEY_FILE")
        if not tenant or not key_path:
            raise ValueError("media requires an ingress-isolated tenant and scope key file")
        with open(key_path, "rb") as key_file:
            key = key_file.read(4097)
        if not 32 <= len(key) <= 4096:
            raise ValueError("scope key file must contain 32–4096 bytes")
        scope = hmac.new(key, b"shim-media/v1\0" + tenant.encode(), hashlib.sha256).hexdigest()
    app[MEDIA], app[MEDIA_SCOPE] = adapter, scope
    app[CONTRACT] = ContractGateway()
    app.on_startup.append(adapter.start)
    app.on_cleanup.append(adapter.stop)
    app.router.add_get("/shim_health", shim_health)
    app.router.add_route("*", "/{tail:.*}", handle)
    return app


def main():
    log(f"inference-gateway listening :{PORT}")
    web.run_app(create_app(), host=os.environ.get("SHIM_HOST", "127.0.0.1"), port=PORT,
                access_log=None, handler_cancellation=True,
                shutdown_timeout=float(os.environ.get("SHIM_SHUTDOWN_SECONDS", "60")))


if __name__ == "__main__":
    main()
