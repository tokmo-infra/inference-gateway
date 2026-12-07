"""Opt-in Shim adapter; all codecs run in independent local services."""
import asyncio
import base64
import binascii
import os
import re

from aiohttp import ClientError, ClientSession, ClientTimeout, UnixConnector
from shim_media.media_formats import (ALIASES, GLM_VIDEO, IMAGE_TYPES, NATIVE_IMAGES,
                           VIDEO_INPUT, VIDEO_TYPES, upload_digest, KIMI_PROFILE,
                           KIMI_INPUT, KIMI_VIDEO_INPUT, KIMI_PROCESS_SECONDS, DEEPSEEK_INPUT,
                           DEEPSEEK_PROCESS_SECONDS, DEEPSEEK_RESULT_SECONDS)

MODEL_NAMES = frozenset({'kimi-k3.1-pro', 'deepseek-v4.1-flash', 'deepseek-v4.1-flash-1017',
                         'deepseek-4.1-flash', 'glm-5.3-flash'})
MEDIA_PARAMETER = re.compile(r'[a-z0-9!#$&^_.+-]+=(?:[a-z0-9!#$&^_.+-]+|"[^";,]*")', re.I | re.ASCII)
INLINE_CHUNK = 65536
LOOKUP_MIN = 256 * 1024  # small media are cheaper to submit directly


class ShimMediaError(Exception):
    def __init__(self, code, status, location=''):
        super().__init__(code)
        self.code, self.status, self.location = code, status, location


def data_header(url):
    comma = url.find(',', 0, 256)
    if comma < 0 or url[:5].lower() != 'data:':
        return None
    declared, *parameters = url[5:comma].split(';')
    if not parameters or parameters[-1].lower() != 'base64':
        return None
    if not all(MEDIA_PARAMETER.fullmatch(value) for value in parameters[:-1]):
        return None
    declared = declared.lower()
    mime = ALIASES.get(declared, declared)
    canonical = url[:comma] == 'data:' + mime + ';base64'
    return mime, comma + 1, declared, canonical


def inline_chunks(url, offset):
    for i in range(offset, len(url), INLINE_CHUNK):
        end = i + INLINE_CHUNK
        chunk = url[i:end]
        if end < len(url) and '=' in chunk:
            raise ValueError('Base64 padding before end')
        yield base64.b64decode(chunk, validate=True)


async def stream_inline(url, offset):
    for chunk in inline_chunks(url, offset):
        yield chunk
        await asyncio.sleep(0)


def inline_key(kind, profile, scope, mime, url, offset, limit):
    # Hash the canonical representation without decoding the full input on a hit.
    # A fresh upload still decodes with strict checks and the Worker verifies its key.
    length = len(url)-offset
    if length < 4 or length % 4:
        raise ValueError('Invalid Base64 length')
    if decoded_length(url,offset) > limit:
        raise ShimMediaError('media_too_large', 413)
    digest = upload_digest(kind, profile, scope, mime)
    tail = len(url)-4
    for i in range(offset,tail,INLINE_CHUNK):
        chunk = url[i:min(i+INLINE_CHUNK,tail)]
        if '=' in chunk:
            raise ValueError('Base64 padding before end')
        digest.update(chunk.encode('ascii'))
    digest.update(base64.b64encode(base64.b64decode(url[tail:],validate=True)))
    return digest.hexdigest()


class MediaAdapter:
    def __init__(self, *, enabled=False, video=False, reuse_upload=True, socket_path=None):
        self.enabled = enabled
        self.video = video
        self.reuse_upload = reuse_upload
        self.socket_path = socket_path or os.environ.get('SHIM_MEDIA_SOCKET', '/run/shim-media/jobs.sock')
        self.session = None
        self.tokens = asyncio.Semaphore(30)

    async def start(self, app):
        if not self.enabled:
            return
        self.session=ClientSession(connector=UnixConnector(path=self.socket_path,limit=64),
                                   timeout=ClientTimeout(total=10),trust_env=False)

    async def stop(self, app):
        if self.session is not None:
            await self.session.close()
            self.session = None

    async def convert(self, kind, mime, url, offset, scope, location, profile='default', bare=False):
        if self.session is None or kind=='video' and not self.video:
            raise ShimMediaError('media_conversion_not_enabled', 400, location)
        accepted = {'video/mp4'} if kind == 'video' else NATIVE_IMAGES
        if profile == 'deepseek':
            accepted = accepted | {'image/gif'}
        kimi = profile == KIMI_PROFILE
        deepseek = profile == 'deepseek'
        limit = (KIMI_VIDEO_INPUT if kimi and kind == 'video' else KIMI_INPUT if kimi else
                 DEEPSEEK_INPUT if deepseek else 40 * 2**20 if kind == 'image' else VIDEO_INPUT)
        if len(url) - offset > ((limit+2)//3)*4:
            raise ShimMediaError('media_too_large', 413, location)
        try:
            if kimi and self.tokens.locked():
                raise ShimMediaError('media_queue_full', 429, location)
            await asyncio.wait_for(self.tokens.acquire(), KIMI_PROCESS_SECONDS if kimi else .2)
        except asyncio.TimeoutError as exc:
            raise ShimMediaError('media_queue_full', 429 if kimi else 503, location) from exc
        try:
            c = self.session
            headers = {'Content-Type':mime,'X-Media-Scope':scope,'X-Media-Profile':profile}
            base = 'http://media/' + kind + '/v1/'
            query = '?skip_unchanged=1&wait=1'
            # K31's admission wait has no independent short expiry. Bound each
            # processing job in Worker; the configured ingress deadline still
            # cancels this await. Do not cap a valid queued job at 4/21 seconds.
            response_timeout = ClientTimeout(total=None if kimi else DEEPSEEK_RESULT_SECONDS if deepseek else 4 if kind == 'image' else 21,
                                             sock_read=900 if kimi else None)
            if self.reuse_upload and len(url) - offset >= LOOKUP_MIN:
                key = await asyncio.to_thread(inline_key, kind, profile, scope, mime, url, offset, limit)
                lookup_headers = {**headers, 'X-Media-Type':mime}
                async with c.get(base+'lookup/'+key+query, headers=lookup_headers,
                                 timeout=response_timeout) as res:
                    if res.status != 404:
                        return await self.read_result(res, url, offset, location, bare, accepted)
                headers['X-Media-Key'] = key  # Worker verifies against uploaded bytes.
            async with c.post(base+'jobs', headers=headers, data=stream_inline(url, offset),
                              timeout=ClientTimeout(total=KIMI_PROCESS_SECONDS if kimi else DEEPSEEK_PROCESS_SECONDS)
                              if kimi or deepseek else c.timeout) as res:
                body = await res.json()
                if res.status != 202:
                    raise ShimMediaError(body.get('error','media_worker_failed'), res.status, location)
            async with c.get(base+'jobs/'+body['id']+query, headers=headers, timeout=response_timeout) as res:
                if res.status != 404:
                    return await self.read_result(res, url, offset, location, bare, accepted)
            raise ShimMediaError('media_worker_unavailable',503,location)
        except ShimMediaError as exc:
            if not exc.location:
                exc.location = location
            raise
        except (binascii.Error, ValueError) as exc:
            raise ShimMediaError('invalid_media',400,location) from exc
        except (ClientError, OSError) as exc:
            # aiohttp may wrap an invalid Base64 chunk in a payload-write error.
            code = 'invalid_media' if isinstance(exc.__cause__, (ValueError,binascii.Error)) else 'media_worker_unavailable'
            raise ShimMediaError(code, 400 if code == 'invalid_media' else 503, location) from exc
        except asyncio.TimeoutError as exc:
            raise ShimMediaError('media_conversion_timeout',504,location) from exc
        finally:
            self.tokens.release()

    @staticmethod
    async def read_result(res, url, offset, location, bare, accepted):
        if res.status == 204:
            mime = res.headers.get('X-Media-Type')
            if mime not in accepted:
                raise ShimMediaError('media_worker_invalid_result', 502, location)
            prefix = 'data:' + mime + ';base64,'
            return mime, (url if bare or url[:offset]==prefix else prefix+url[offset:]), False
        if res.status == 200:
            mime = res.headers.get('Content-Type')
            if mime not in accepted:
                raise ShimMediaError('media_worker_invalid_result', 502, location)
            return mime, await asyncio.to_thread(_encode, mime, await res.read(), bare), True
        if res.status == 202:
            raise ShimMediaError('media_conversion_timeout',504,location)
        body = await res.json()
        raise ShimMediaError(body.get('error','media_worker_failed'), res.status, location)

    async def transform(self, body, *, api='chat/completions', owner='legacy', scope=None):
        """Mutate a private request copy. Owner and scope come from binding and auth."""
        if owner != 'worker':
            return []
        model = body.get('model')
        if not isinstance(model, str) or model not in MODEL_NAMES:
            return []
        if owner not in ('legacy', 'backend', 'worker'):
            raise ValueError('unknown media owner')
        slots = list(media_parts(body, api))
        for where, part, _ in slots:
            field = media_url_field(part['type'])
            value = part.get(field)
            if field == 'source':
                if isinstance(value, dict) and value.get('type') == 'url':
                    raise ShimMediaError('media_url_not_supported', 400, where + '.source.url')
            else:
                url = value.get('url') if isinstance(value, dict) else value
                if isinstance(url, str) and not url.lower().startswith('data:'):
                    raise ShimMediaError('media_url_not_supported', 400,
                                         where + '.' + field + ('.url' if isinstance(value, dict) else ''))
        if owner != 'worker' or not slots:
            return []
        if not self.enabled or self.session is None or not isinstance(scope, str) or not re.fullmatch(r'[a-f0-9]{64}', scope):
            raise ShimMediaError('media_worker_unavailable', 503)
        kimi, glm = model == 'kimi-k3.1-pro', model == 'glm-5.3-flash'
        image_profile = 'kimi-live-v1' if kimi else 'glm-image-v1' if glm else 'deepseek'
        video_profile = KIMI_PROFILE if kimi else 'glm-video-v1' if glm else 'default'
        video_supported = glm or (kimi and api == 'chat/completions')
        video_types = (GLM_VIDEO if glm else VIDEO_TYPES.keys() - {'video/x-matroska'})
        candidates, rewrites = [], []
        videos = 0
        for where, part, user in slots:
            mode = part.get('type')
            kind = IMAGE_OR_VIDEO[mode]
            bare = mode in ('image','video')
            field = 'source' if bare else kind+'_url'
            media = part.get(field)
            if bare:
                if not isinstance(media, dict):
                    raise ShimMediaError('invalid_media',400,where)
                if media.get('type') == 'url':
                    raise ShimMediaError('media_url_not_supported',400,where)
                if media.get('type') != 'base64':
                    continue
                url = media.get('data')
                declared = media.get('media_type')
                mime = ALIASES.get(declared.lower(),declared.lower()) if isinstance(declared,str) else ''
                off, canonical = 0, declared == mime
            else:
                url = media.get('url') if isinstance(media,dict) else media
                if isinstance(url,str) and not url.lower().startswith('data:'):
                    raise ShimMediaError('media_url_not_supported',400,where)
                head = data_header(url) if isinstance(url,str) else None
                if not head:
                    raise ShimMediaError('invalid_media',400,where)
                mime,off,declared,canonical = head
            if not isinstance(url,str) or len(url)==off:
                raise ShimMediaError('invalid_media',400,where)
            if kind == 'video':
                if not video_supported:
                    raise ShimMediaError('video_not_supported',400,where)
                if (glm and api != 'chat/completions' and not user) or mime not in video_types:
                    raise ShimMediaError('unsupported_media_type',400,where)
                videos += 1
                if videos > 1:
                    raise ShimMediaError('too_many_videos',400,where)
            elif mime not in IMAGE_TYPES:
                raise ShimMediaError('unsupported_media_type',400,where)
            candidates.append((where,part,mode,kind,field,media,bare,mime,off,url,declared))
        if not candidates:
            return []
        for where,part,mode,kind,field,media,bare,mime,off,url,declared in candidates:
            try:
                out_mime,out,changed = await self.convert(kind,mime,url,off,scope,where,
                    image_profile if kind=='image' else video_profile,bare)
            except ShimMediaError as exc:
                # Kimi documents GIF/WebP animation via the Chat image field.
                if exc.code != 'media_is_animated' or not (kimi and video_supported and self.video):
                    raise
                videos += 1
                if videos > 1:
                    raise ShimMediaError('too_many_videos',400,where)
                out_mime,out,changed = await self.convert('video',mime,url,off,scope,where,video_profile)
                part.pop(field)
                part.update({'type':'video_url','video_url':{'url':out}})
            else:
                if bare:
                    media.update({'media_type':out_mime,'data':out})
                elif isinstance(media,dict):
                    media['url'] = out
                elif api == 'chat/completions' and kimi:
                    part[field] = {'url':out}
                    if out == url and not changed:
                        rewrites.append((mode+':string','object'))
                else:
                    part[field] = out
            if changed:
                part.pop('uuid',None)
                if isinstance(media,dict):
                    media.pop('uuid',None)
            if out != url or declared != out_mime or changed:
                rewrites.append((declared,out_mime))
        # Never emit original URLs or media bytes in logs/headers.
        return [f'media:{a}->{b}={rewrites.count((a,b))}' for a,b in sorted(set(rewrites))]


IMAGE_OR_VIDEO = {'image_url':'image','video_url':'video','input_image':'image','input_video':'video',
                  'image':'image','video':'video'}


def media_url_field(mode):
    return 'source' if mode in ('image', 'video') else IMAGE_OR_VIDEO[mode] + '_url'


def media_parts(body, api):
    response = api == 'responses'
    messages = api in ('messages','messages/count_tokens')
    root = 'input' if response else 'messages'
    types = ({'input_image','input_video','video_url'} if response else {'image','video'} if messages
             else {'image_url','video_url'})
    def parts(content, path, user, tool_result=False):
        if not isinstance(content, list):
            return
        for j,part in enumerate(content):
            if not isinstance(part,dict) or not isinstance(part.get('type'),str):
                continue
            where = f'{path}[{j}]'
            if part['type'] in types:
                yield where, part, user
            elif tool_result and part['type'] == 'tool_result':
                yield from parts(part.get('content'), where + '.content', user)

    deepseek = body.get('model') in ('deepseek-v4.1-flash', 'deepseek-v4.1-flash-1017', 'deepseek-4.1-flash')
    roots = (root, 'previous_input_messages') if response and deepseek else (root,)
    for key in roots:
        nodes = body.get(key)
        if not isinstance(nodes,list):
            continue
        for i,msg in enumerate(nodes):
            if not isinstance(msg,dict):
                continue
            path = f'{key}[{i}]'
            user = msg.get('role') == 'user'
            if response and msg.get('type') == 'function_call_output':
                yield from parts(msg.get('output'), path + '.output', user)
            elif not response or msg.get('type') in (None, 'message'):
                yield from parts(msg.get('content'), path + '.content', user, messages)


def decoded_length(data, offset):
    return (len(data)-offset)//4*3-(2 if data.endswith('==') else 1 if data.endswith('=') else 0)


def _encode(mime, payload, bare):
    data = base64.b64encode(payload).decode('ascii')
    return data if bare else 'data:' + mime + ';base64,' + data
