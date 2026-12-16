"""Inline media contract shared by the shim and its independent workers."""
import hashlib

POLICY = 'shim-media-v5'
REMOTE_IMAGE_PROFILE = 'remote-image-v1'
REMOTE_DS, REMOTE_KIMI, REMOTE_GLM = 'remote-ds-v2', 'remote-kimi-v2', 'remote-glm-v2'
KIMI_REMOTE_VIDEO = 'remote-kimi-video-v1'
VIDEO_FRAMES = 'video-frames-v1'
REMOTE_FRAMES = 'remote-video-frames-v1'
VIDEO_FRAME_MIME = 'application/vnd.shim.frames+json'
VIDEO_FRAME_PROFILES = frozenset({VIDEO_FRAMES, REMOTE_FRAMES})
REMOTE_VIDEOS = frozenset({KIMI_REMOTE_VIDEO, REMOTE_FRAMES})
REMOTE_VIDEO_INPUT = 150 * 2**20
REMOTE_ANIM = 'remote-kimi-animation-v2'
REMOTE_STILLS = frozenset({REMOTE_IMAGE_PROFILE, REMOTE_DS, REMOTE_KIMI, REMOTE_GLM})
DEEPSEEK_IMAGE_PROFILES = REMOTE_STILLS | {'deepseek', 'glm-inline-v2'}
HTTP_IMAGE_INPUT = 128 * 2**20
HTTP_IMAGE_PIXELS = 24_000_000


# Check source size before conversion; the model sees a separate output limit.
# DeepSeek's model-facing image is checked only after per-image normalization.
DEEPSEEK_INPUT = 128 * 2**20
DEEPSEEK_PIXELS = 100_000_000
DEEPSEEK_PROCESS_SECONDS = 60.0
DEEPSEEK_QUEUE_SECONDS = 30.0
DEEPSEEK_RESULT_SECONDS = 95.0
DEEPSEEK_DECODE_MEMORY = 2 * 2**30
DEEPSEEK_MAX_EDGE = 8192


def policy_version(profile, kind=None):
    # Version the key with the policy so new rules invalidate old failures and video results.
    if profile == 'deepseek':
        return 'shim-media-ds-v6'
    if profile == REMOTE_IMAGE_PROFILE:
        return 'shim-media-http-image-v1'
    if profile == KIMI_PROFILE and kind == 'video':
        return 'shim-media-kimi-video-v6'
    return POLICY


def job_digest(kind, profile, scope, mime):
    return hashlib.sha256(f'{policy_version(profile, kind)}:{kind}:{profile}:{scope}:{mime}\0'.encode())


def upload_digest(kind, profile, scope, mime):
    h = job_digest(kind, profile, scope, mime)
    h.update(b'inline-base64-v1\0')
    return h

# The worker decides if native bytes are already within the selected profile.
IMAGE_PROFILES = REMOTE_STILLS | frozenset({'default', 'kimi', 'kimi-live-v1', 'deepseek', REMOTE_IMAGE_PROFILE, 'glm-image-v1', 'glm-inline-v2'})
VIDEO_PROFILES = REMOTE_VIDEOS | VIDEO_FRAME_PROFILES | frozenset({REMOTE_ANIM, 'default', 'kimi-live-v1', 'glm-video-v1'})
GLM_VIDEO = frozenset({'video/mp4','video/mov','video/x-matroska','video/webm'})
VIDEO_INPUT = 150 * 2**20
IMAGE_LIMIT = 4 * 2**20
NATIVE_IMAGES = frozenset({'image/jpeg', 'image/png', 'image/webp'})
NATIVE_VIDEOS = frozenset({'video/mp4'})
ANIM_TYPES = {'image/gif': 'GIF', 'image/webp': 'WEBP'}
IMAGE_TYPES = {
    'image/jpeg': 'JPEG', 'image/png': 'PNG', 'image/webp': 'WEBP',
    'image/gif': 'GIF', 'image/bmp': 'BMP',
    'image/heic': 'HEIF', 'image/heif': 'HEIF', 'image/avif': 'AVIF',
}
HTTP_IMAGE_TYPES = frozenset(IMAGE_TYPES)
VIDEO_TYPES = {
    'video/mp4': 'mov', 'video/mpeg': 'mpeg', 'video/mpg': 'mpeg',
    'video/mov': 'mov', 'video/avi': 'avi', 'video/x-flv': 'flv',
    'video/webm': 'matroska', 'video/wmv': 'asf', 'video/3gpp': 'mov',
    'video/x-matroska': 'matroska',
}
ALIASES = {
    'image/jpg': 'image/jpeg', 'image/pjpeg': 'image/jpeg', 'image/mpo': 'image/jpeg',
    'image/x-png': 'image/png', 'image/apng': 'image/png', 'image/x-ms-bmp': 'image/bmp',
    'image/x-bmp': 'image/bmp', 'image/x-webp': 'image/webp',
    'video/quicktime': 'video/mov', 'video/x-msvideo': 'video/avi',
    'video/flv': 'video/x-flv', 'video/x-ms-wmv': 'video/wmv',
    'video/mkv': 'video/x-matroska',
}

# No published vendor limits exist for these codec operations. These values
# come from the verified production K31 Router, now executed only in Worker.
KIMI_PROFILE = 'kimi-live-v1'
KIMI_JOBS = REMOTE_VIDEOS | VIDEO_FRAME_PROFILES | {KIMI_PROFILE}
KIMI_INPUT = 256 * 2**20  # Image admission and codec workspace budget.
KIMI_VIDEO_INPUT = 100 * 2**20  # Legacy Python ingress and native backend ceiling.
KIMI_VIDEO_SOURCE = VIDEO_INPUT  # Larger sources must be normalized first.
KIMI_PIXELS = 178_956_970
KIMI_PROCESS_SECONDS = 210.0
KIMI_FFMPEG_SECONDS = 90.0

REMOTE_PIXELS = {REMOTE_IMAGE_PROFILE: HTTP_IMAGE_PIXELS, REMOTE_DS: DEEPSEEK_PIXELS, REMOTE_KIMI: KIMI_PIXELS, REMOTE_GLM: 178_956_970}
