"""The subprocess that handles one local media conversion. Never fetch a URL."""
import argparse
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import warnings

from PIL import Image, ImageOps
import pillow_heif
from .media_formats import (ANIM_TYPES, IMAGE_LIMIT, IMAGE_PROFILES, IMAGE_TYPES, NATIVE_IMAGES,
                           VIDEO_PROFILES, VIDEO_TYPES, KIMI_PROFILE, KIMI_PIXELS, KIMI_INPUT,
                           DEEPSEEK_PIXELS, DEEPSEEK_MAX_EDGE, REMOTE_IMAGE_PROFILE,
                           DEEPSEEK_IMAGE_PROFILES, REMOTE_DS, HTTP_IMAGE_TYPES, REMOTE_STILLS, REMOTE_PIXELS, REMOTE_ANIM,
                           REMOTE_VIDEOS, KIMI_JOBS, VIDEO_FRAME_PROFILES, VIDEO_FRAME_MIME)
from .video_preprocess import PROFILE as GLM_FRAMES, MIME as GLM_FRAMES_MIME, VideoError, preprocess_video

MIB = 1024 * 1024
IMAGE_PIXELS = 12_000_000
IMAGE_OUT = 48 * MIB
VIDEO_OUT = 100_000_000
ANIM_MAX_FRAMES = 96
ANIM_MAX_SECONDS = 60
ANIM_SCRATCH = 192 * MIB


class MediaError(Exception):
    pass


def is_gain_map_pair(im):
    # Pillow reports some Ultra HDR JPEGs as MPO when only the auxiliary
    # JPEG has the Adobe gain-map XMP. Never flatten an arbitrary stereo pair.
    if im.n_frames != 2:
        return False
    primary, auxiliary = im.mpinfo[0xB002]
    if (primary['Attribute']['MPType'] != 'Baseline MP Primary Image'
            or auxiliary['Attribute']['MPType'] != 'Undefined'):
        return False
    width, height = im.size
    # seek() reuses the first frame's info dict. Require the extension in
    # the second frame itself and leave the original decoder on the primary.
    with Image.open(im.filename, formats=['JPEG']) as other:
        other.info.pop('xmp', None)
        other.seek(1)
        xmp = other.info.get('xmp', b'')
        return (other.width <= width and other.height <= height
                and b'http://ns.adobe.com/hdr-gain-map/1.0/' in xmp
                and b'hdrgm:Version' in xmp)


def image_open(path, formats, max_pixels=IMAGE_PIXELS):
    im = Image.open(path, formats=sorted(formats))
    try:
        if im.width * im.height > max_pixels:
            raise MediaError('media_too_large')
        if im.format not in formats:
            if im.format != 'MPO' or 'JPEG' not in formats or not is_gain_map_pair(im):
                raise MediaError('invalid_media')
    except Exception:
        im.close()
        raise
    return im


def cells(w, h):
    return math.ceil(w / 28) * math.ceil(h / 28)


def fit(w, h, ok, unit=1):
    def size(scale):
        return tuple(max(unit, int(edge * scale) // unit * unit) for edge in (w, h))
    if ok(*size(1)):
        return size(1)
    lo, hi = 0., 1.
    for _ in range(32):
        mid = (lo + hi) / 2
        if ok(*size(mid)):
            lo = mid
        else:
            hi = mid
    return size(lo)


def ds_span(w, h):
    if w*h < 295_936:
        s = math.sqrt(295_936 / (w*h))
        w, h = int(w*s), int(h*s)
    return math.ceil(h / 42) * (math.ceil(w / 42) + 1) + 2


def ds_size(w, h):
    if ds_span(w, h) <= 1024 and max(w, h) <= DEEPSEEK_MAX_EDGE:
        return w, h
    ratio = h / w
    cols = math.sqrt(1022 / ratio + .25) - .5
    rows = cols * ratio
    if cols >= 1 and rows >= 1:
        scale = min(1, math.floor(cols) * 42 / w, math.floor(rows) * 42 / h)
        target = min(w, max(14, int(w*scale)//14*14)), min(h, max(14, int(h*scale)//14*14))
        if ds_span(*target) <= 1024 and max(target) <= DEEPSEEK_MAX_EDGE:
            return target
    # Very thin images need padding: repeatedly shrinking the same extreme
    # aspect ratio can exceed the token budget again during minimum-area upscale.
    edge = DEEPSEEK_MAX_EDGE // 42 * 42
    return (42, min(h, edge)) if h >= w else (min(w, edge), 42)


def ds_output_ok(size, byte_count):
    return byte_count <= IMAGE_LIMIT and max(size) <= DEEPSEEK_MAX_EDGE and ds_span(*size) <= 1024


def ds_pad(pic, target, alpha):
    color = (0,0,0,0) if alpha else (127,127,127)
    scale = min(target[0]/pic.width, target[1]/pic.height)
    size = tuple(round(edge*scale) for edge in pic.size)
    if min(size) < 1:
        # Pillow's contain()/pad() can round a very thin axis down to zero.
        resized = pic.resize(tuple(max(1, edge) for edge in size), Image.Resampling.LANCZOS)
        canvas = Image.new(pic.mode, target, color)
        canvas.paste(resized, tuple((target[i]-resized.size[i])//2 for i in (0,1)))
        return canvas
    return ImageOps.pad(pic, target, Image.Resampling.LANCZOS, color=color)


def still(mime, src, dst, profile='default', reserved_pixels=None):
    remote = profile in REMOTE_STILLS
    if mime not in IMAGE_TYPES or remote and mime not in HTTP_IMAGE_TYPES:
        raise MediaError('unsupported_media_type')
    source_pixels = (KIMI_PIXELS if profile == KIMI_PROFILE else
                     REMOTE_PIXELS[profile] if remote else DEEPSEEK_PIXELS if profile in DEEPSEEK_IMAGE_PROFILES else IMAGE_PIXELS)
    if remote and reserved_pixels is not None:
        source_pixels = min(source_pixels, reserved_pixels)
    with image_open(src, {IMAGE_TYPES[mime]}, source_pixels) as im:
        gain_map = im.format == 'MPO' or (im.format == 'JPEG' and 'mp' in im.info
                                          and b'hdrgm:Version' in im.info.get('xmp', b''))
        animated = not gain_map and (getattr(im, 'is_animated', False) or getattr(im, 'n_frames', 1) > 1)
        if animated:
            if profile not in ('deepseek', REMOTE_DS) or mime not in (*ANIM_TYPES, 'image/png', 'image/avif'):
                raise MediaError('media_is_animated' if mime in ANIM_TYPES else 'unsupported_animation')
            # APNG may have a non-animated poster before the first actual frame.
            im.seek(1 if getattr(im, 'default_image', False) else 0)
        if not gain_map and profile == KIMI_PROFILE and mime in NATIVE_IMAGES:
            # Match production: structural validation, no full RGB decode or
            # resize in the gateway. The engine owns the model pixel budget.
            im.verify()
            os.link(src, dst)
            return mime, False
        # Decode once to reject corrupt bytes even for the MIME-only alias.
        im.load()
        orientation = im.getexif().get(274, 1)
        w,h = im.size[::-1] if orientation in (5,6,7,8) else im.size
        target = (fit(w,h,lambda x,y: cells(x,y)<=4096) if profile=='kimi' else
                  ds_size(w,h) if profile in DEEPSEEK_IMAGE_PROFILES else (w,h))
        limit = KIMI_INPUT if profile == KIMI_PROFILE else IMAGE_LIMIT if profile != 'default' else IMAGE_OUT
        native = NATIVE_IMAGES | {'image/gif'} if profile in DEEPSEEK_IMAGE_PROFILES else NATIVE_IMAGES
        if profile == 'glm-inline-v2':
            native = {'image/jpeg', 'image/png'}
        if not animated and not gain_map and not remote and mime in native and target == (w,h) and src.stat().st_size <= limit:
            os.link(src, dst)
            return mime, False
        if orientation != 1:
            ImageOps.exif_transpose(im, in_place=True)
        if profile in ('default', KIMI_PROFILE) or (profile=='glm-image-v1' and mime not in NATIVE_IMAGES):
            pic = im if im.mode in {'P', 'L', 'LA', 'RGB', 'RGBA'} else im.convert('RGBA')
            kwargs = {'icc_profile': im.info['icc_profile']} if im.info.get('icc_profile') else {}
            pic.save(dst, 'PNG', compress_level=1, **kwargs)
            if dst.stat().st_size <= limit:return 'image/png', True
            if profile in ('default', KIMI_PROFILE):raise MediaError('media_too_large')
        alpha = im.has_transparency_data
        out_jpeg = not alpha and (profile in DEEPSEEK_IMAGE_PROFILES or mime=='image/jpeg' or
                                  profile=='glm-image-v1' and mime!='image/png')
        pic = im.convert('RGBA' if alpha else 'RGB')
        pic.info.clear()
        if target != pic.size:
            if profile in DEEPSEEK_IMAGE_PROFILES:
                pic = ds_pad(pic, target, alpha)
            else:
                pic.thumbnail(target, Image.Resampling.LANCZOS)
        for _ in range(12):
            if out_jpeg:
                pic.save(dst, 'JPEG', quality=88, subsampling=0, optimize=profile=='kimi')
            else:
                pic.save(dst, 'PNG', compress_level=1 if profile=='glm-image-v1' else 6)
            size=dst.stat().st_size
            if size <= limit and (profile not in DEEPSEEK_IMAGE_PROFILES or ds_output_ok(pic.size, size)):
                return ('image/jpeg' if out_jpeg else 'image/png'), True
            shrink = (min(.875,.95*math.sqrt(limit/size)) if profile=='glm-image-v1'
                      else .8 if profile=='kimi' else .875)
            target = tuple(max(1,int(x*shrink)) for x in pic.size)
            if profile in DEEPSEEK_IMAGE_PROFILES:
                target = ds_size(*target)
                pic = ds_pad(pic, target, alpha)
            else:
                pic = pic.resize(target, Image.Resampling.LANCZOS)
        raise MediaError('media_too_large')


def animation(mime, src, scratch, profile='default'):
    scratch.mkdir(mode=0o700)
    total_ms, total_bytes = 0, 0
    lines = ['ffconcat version 1.0']
    with image_open(src, {ANIM_TYPES[mime]}, KIMI_PIXELS if profile in (KIMI_PROFILE, REMOTE_ANIM) else IMAGE_PIXELS) as im:
        count = getattr(im, 'n_frames', 1)
        if count <= 1 or profile != KIMI_PROFILE and count > ANIM_MAX_FRAMES:
            raise MediaError('unsupported_animation' if count <= 1 else 'media_too_large')
        if profile == REMOTE_ANIM and count * im.width * im.height > 240_000_000:
            raise MediaError('media_too_large')
        for index in range(count):
            im.seek(index)
            frame = im.convert('RGBA')
            delay = max(1, int(im.info.get('duration', 100)))
            total_ms += delay
            if profile != KIMI_PROFILE and total_ms > ANIM_MAX_SECONDS * 1000:
                raise MediaError('media_too_large')
            frame.thumbnail((1920, 1080), Image.Resampling.LANCZOS)
            # MP4/H.264 does not have alpha: composite against a fixed white background.
            rgb = Image.new('RGB', frame.size, 'white')
            rgb.paste(frame, mask=frame.getchannel('A'))
            name = 'f%04d.png' % index
            path = scratch / name
            rgb.save(path, 'PNG', compress_level=1)
            total_bytes += path.stat().st_size
            if total_bytes > (KIMI_INPUT if profile == KIMI_PROFILE else ANIM_SCRATCH):
                raise MediaError('media_too_large')
            lines.extend(('file ' + name, 'option framerate 1000', 'duration %.3f' % (delay / 1000)))
        # ffconcat needs a following frame for the final duration.
        lines.extend(('file f%04d.png' % (count - 1), 'option framerate 1000'))
    listing = scratch / 'list.ffconcat'
    listing.write_text('\n'.join(lines) + '\n', encoding='ascii')
    return listing, total_ms / 1000


def mpeg_demuxer(src):
    with src.open('rb') as f:
        header = f.read(5 * 192 + 4)
    # MPEG video is seen as program streams, elementary streams and TS.
    # Choose only a known demuxer; do not auto-probe arbitrary user inputs.
    if any(len(header) > start+4*step and all(header[start+n*step] == 0x47 for n in range(5))
           for start,step in ((0,188),(4,192),(0,204))):
        return 'mpegts'
    if header.startswith(b'\0\0\x01\xb3') or header.startswith(b'\0\0\x01\xb8'):
        return 'mpegvideo'
    return 'mpeg'


def probe(ffmpeg, source):
    with subprocess.Popen([ffmpeg,'-nostdin','-hide_banner','-protocol_whitelist','file,pipe',*source],
                          stdout=subprocess.DEVNULL,stderr=subprocess.PIPE) as proc:
        log=proc.stderr.read(65536)
        if len(log)==65536:proc.kill()
    log=log.decode(errors='replace')
    video=next((line for line in log.splitlines() if 'Stream #' in line and 'Video:' in line
                and 'attached pic' not in line), '')
    # A stream identifier is also written as e.g. [0x1]. Only match the
    # dimension field, which follows a comma in the stream description.
    wh=re.search(r',\s+([1-9]\d{0,4})x([1-9]\d{0,4})\b',video)
    rate=re.search(r'\b([0-9.]+) fps\b',video)
    duration=re.search(r'Duration:\s*(\d+):(\d+):([0-9.]+)',log)
    seconds=(int(duration[1])*3600+int(duration[2])*60+float(duration[3])) if duration else None
    return (int(wh[1]),int(wh[2]),min(240,max(1,float(rate[1]) if rate else 25)),seconds,video) if wh else None


def moving(mime, src, dst, scratch, ffmpeg, profile='default'):
    if profile in KIMI_JOBS and mime in VIDEO_TYPES:
        from .kimi_video import normalize_video, response_frames, MediaPolicyError, VIDEO_TOKENS
        raw = src.read_bytes()
        try:
            normalized, out_mime, _ = normalize_video(raw, VIDEO_TOKENS, native=profile == KIMI_PROFILE and mime == 'video/mp4',
                remote=profile in REMOTE_VIDEOS,
                demuxer=mpeg_demuxer(src) if VIDEO_TYPES[mime] == 'mpeg' else VIDEO_TYPES[mime], spool=dst.parent)
            if profile in VIDEO_FRAME_PROFILES:
                dst.write_bytes(response_frames(normalized))
                return VIDEO_FRAME_MIME, True
        except MediaPolicyError as exc:
            raise MediaError('invalid_or_oversized_video') from exc
        if normalized is raw:
            os.link(src, dst)
            return out_mime, False
        dst.write_bytes(normalized)
        return out_mime, True
    if not ffmpeg:
        # The media extra ships a pinned executable; systemd may have no
        # system ffmpeg on PATH. Preserve the explicit deployment override.
        from imageio_ffmpeg import get_ffmpeg_exe
        ffmpeg = get_ffmpeg_exe()
    glm = profile == 'glm-video-v1'
    max_bytes = 32*MIB if glm else VIDEO_OUT
    scale = "scale=w='if(gte(iw,ih),min(1920,iw),min(1080,iw))':h='if(gte(iw,ih),min(1080,ih),min(1920,ih))':force_original_aspect_ratio=decrease:force_divisible_by=2"
    original_seconds=None
    if mime in ANIM_TYPES:
        listing, duration = animation(mime, src, scratch, profile)
        # Use only the concat manifest and filenames generated by this process.
        source = ['-f', 'concat', '-safe', '0', '-i', str(listing)]
        # Materialize the hold intervals before trimming the sentinel. In VFR MP4,
        # the muxer can extrapolate an extra hold for the final sentinel frame.
        scale = 'fps=25:round=up,' + scale
        timing = ['-t', '%.3f' % duration]
    elif mime in VIDEO_TYPES:
        demuxer = VIDEO_TYPES[mime]
        mov_opts=['-enable_drefs','0','-use_absolute_path','0'] if demuxer=='mov' else []
        source = ['-f', mpeg_demuxer(src) if demuxer == 'mpeg' else demuxer,*mov_opts, '-i', str(src)]
        timing = []
        info=probe(ffmpeg,source)
        if not info:raise MediaError('invalid_or_oversized_video')
        w,h,fps,original_seconds,layout=info
        # Short MPEG program streams can report only one packet interval as
        # container duration. Decode the entire stream and bound the output.
        if demuxer=='mpeg' and original_seconds is not None and original_seconds<.1:
            original_seconds=None
        if not w*h or w*h>3840*2160 or original_seconds and original_seconds>600:
            raise MediaError('media_too_large')
        n=min(96,max(1,round(original_seconds*min(fps,8)))) if original_seconds else 96
        count_for_pass=max(1,round(original_seconds*min(fps,8))) if original_seconds else 97
        if glm:
            if not original_seconds:
                raise MediaError('invalid_or_oversized_video')
            n=max(1,min(96,math.floor(original_seconds*min(fps,8)+1e-6)))
            count_for_pass=max(1,round(original_seconds*fps))
        sides = (1280,720) if glm else (1920,1080)
        decoded = (128 if glm else 256)*MIB
        def fits(x,y,frames):
            return (max(x,y)<=sides[0] and min(x,y)<=sides[1] and frames*x*y*3<=decoded
                    and (glm or math.ceil(frames/4)*cells(x,y)<=8192))
        # Native MP4 within the per-asset preset passes with bytes/identity intact.
        if (mime=='video/mp4' and src.stat().st_size<=max_bytes and 'Video: h264' in layout
                and count_for_pass<=96 and (not glm or fps<=8) and fits(w,h,count_for_pass)):
            os.link(src,dst)
            return 'video/mp4',False
        tw,th=fit(w,h,lambda x,y:fits(x,y,n),unit=2)
        scale=f'scale={tw}:{th}:force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1'
        if original_seconds:
            scale=f'setpts=PTS-STARTPTS,fps={n/original_seconds:.10f}:round=near,'+scale
        else:
            scale=f'setpts=PTS-STARTPTS,fps={min(fps,8)}:round=up,'+scale
    else:
        raise MediaError('unsupported_media_type')
    cmd = [ffmpeg, '-nostdin', '-hide_banner', '-loglevel', 'error', '-y',
           '-protocol_whitelist', 'file,pipe', '-threads', '2', '-filter_threads', '1',
           *source, '-map', '0:v:0', *(['-an'] if glm else ['-map','0:a:0?']),
           '-map_metadata', '-1', '-map_chapters', '-1',
           '-vf', scale,
           '-c:v', 'libx264', '-preset', 'veryfast', '-crf', '23', '-pix_fmt', 'yuv420p', '-threads:v', '2',
           '-c:a', 'aac', '-movflags', '+faststart', *timing, '-f', 'mp4', str(dst)]
    # Bound output file growth, without silently truncating long videos.
    import resource
    resource.setrlimit(resource.RLIMIT_FSIZE, (max_bytes, max_bytes))
    with open(os.devnull, 'wb') as null:
        for quality in (('24','32') if glm else ('23','32')):
            cmd[cmd.index('-crf')+1]=quality
            proc = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=null, stderr=null, check=False)
            if proc.returncode == 0 and dst.is_file() and 0 < dst.stat().st_size <= max_bytes:
                if mime not in ANIM_TYPES:
                    output=probe(ffmpeg,['-f','mov','-i',str(dst)])
                    if not output or not output[3] or round(output[3]*output[2])>96:
                        continue
                    if original_seconds and abs(output[3]-original_seconds)>max(.11,1/output[2]):continue
                if profile in (KIMI_PROFILE, REMOTE_ANIM):
                    from .kimi_video import normalize_video, MediaPolicyError, VIDEO_TOKENS
                    try:
                        normalized, _, _ = normalize_video(dst.read_bytes(), VIDEO_TOKENS, spool=dst.parent)
                    except MediaPolicyError as exc:
                        raise MediaError('invalid_or_oversized_video') from exc
                    dst.write_bytes(normalized)
                return 'video/mp4',True
    raise MediaError('invalid_or_oversized_video')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('kind', choices=('image', 'video'))
    parser.add_argument('mime')
    parser.add_argument('src', type=Path)
    parser.add_argument('dst', type=Path)
    parser.add_argument('scratch', type=Path)
    parser.add_argument('--profile',choices=sorted(IMAGE_PROFILES | VIDEO_PROFILES | {GLM_FRAMES}),default='default')
    parser.add_argument('--reserved-pixels', type=int)
    a = parser.parse_args()
    pillow_heif.register_heif_opener(thumbnails=False, decode_threads=1)
    if a.mime == 'image/avif':
        from PIL import AvifImagePlugin
        AvifImagePlugin.DEFAULT_MAX_THREADS = 1
    Image.MAX_IMAGE_PIXELS = (KIMI_PIXELS if a.profile in (KIMI_PROFILE, REMOTE_ANIM) else
                              REMOTE_PIXELS[a.profile] if a.profile in REMOTE_STILLS else
                              DEEPSEEK_PIXELS if a.profile in DEEPSEEK_IMAGE_PROFILES else IMAGE_PIXELS)
    warnings.simplefilter('error', Image.DecompressionBombWarning)
    try:
        if a.kind == 'video' and a.profile == GLM_FRAMES:
            try:
                artifact = preprocess_video(a.src.resolve(), profile=GLM_FRAMES, timeout_ms=18_000,
                    reference_only=True, ffmpeg=os.environ.get('SHIM_MEDIA_FFMPEG', 'ffmpeg'),
                    ffprobe=os.environ.get('SHIM_MEDIA_FFPROBE', 'ffprobe'))
            except VideoError as exc:
                if exc.code in ('resource_limit', 'invalid_input', 'invalid_video', 'unsupported_video'):
                    raise MediaError('video_reference_unsupported') from exc
                if exc.code == 'timeout':
                    raise MediaError('media_conversion_timeout') from exc
                raise
            a.dst.write_bytes(artifact)
            mime, changed = GLM_FRAMES_MIME, True
        elif a.kind == 'image':
            mime,changed = still(a.mime, a.src, a.dst, a.profile, a.reserved_pixels)
        else:
            mime,changed = moving(a.mime, a.src, a.dst, a.scratch, os.environ.get('SHIM_MEDIA_FFMPEG'), a.profile)
        print(json.dumps({'mime': mime,'changed':changed}))
    except MediaError as exc:
        print(json.dumps({'error': str(exc)}))
    except (Image.DecompressionBombError, Image.DecompressionBombWarning):
        print(json.dumps({'error': 'media_too_large'}))
    except FileNotFoundError:
        print(json.dumps({'error': 'media_codec_unavailable'}))
    except (OSError, EOFError, ValueError, SyntaxError):
        print(json.dumps({'error': 'invalid_media'}))


if __name__ == '__main__':
    main()
