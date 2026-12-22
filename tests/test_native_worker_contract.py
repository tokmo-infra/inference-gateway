"""UDS contract tests with a controlled child, plus integration tests with the adjacent shim-codec."""
import base64
from contextlib import contextmanager
import hashlib
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
TARGET = Path(os.getenv('CARGO_TARGET_DIR', ROOT / 'target'))
BINARY = Path(os.getenv('SHIM_MEDIA_BIN') or os.getenv('SHIM_MEDIA_BINARY') or
              (Path(os.environ['RUST_SHIM_BINARY']).with_name('shim-media') if os.getenv('RUST_SHIM_BINARY') else None) or
              next((p for p in (TARGET / 'debug/shim-media', TARGET / 'release/shim-media')
                    if p.is_file()), TARGET / 'debug/shim-media'))
SCOPE = 'a' * 64
HEADERS = {'Content-Type': 'image/png', 'X-Media-Type': 'image/png',
           'X-Media-Scope': SCOPE, 'X-Media-Profile': 'kimi-live-v1'}
VIDEO = {**HEADERS, 'Content-Type': 'video/mp4', 'X-Media-Type': 'video/mp4'}
CODEC = r'''
import json, os, pathlib, sys, time
kind, mime, src, out, scratch, flag, profile, *rest = sys.argv[1:]
assert flag == '--profile' and pathlib.Path(scratch).name == 'scratch'
raw = pathlib.Path(src).read_bytes()
if profile == 'remote-ds-v2':
    assert rest == ['--reserved-pixels', '768']
else:
    assert not rest
if raw.startswith(b'block'):
    pathlib.Path(scratch).write_text(str(os.getpid()))
    time.sleep(60)
if raw == b'bad':
    print(json.dumps({'error': 'invalid_media'}))
    sys.exit(0)
changed = raw.startswith((b'convert', b'\x89PNG'))
if changed:
    pathlib.Path(out).write_bytes(raw[::-1])
else:
    os.link(src, out)
print(json.dumps({'mime': mime, 'changed': changed}))
'''


def key(raw, video=False, wire=True):
    prefix = ('shim-media-kimi-video-v6:video' if video else 'shim-media-v5:image')
    mime = 'video/mp4' if video else 'image/png'
    seed = f'{prefix}:kimi-live-v1:{SCOPE}:{mime}\0'.encode()
    return hashlib.sha256(seed + (b'inline-base64-v1\0' + base64.b64encode(raw) if wire else raw)).hexdigest()


def eventually(check):
    end = time.monotonic() + 5
    while not check():
        if time.monotonic() >= end:
            raise AssertionError('timed out waiting for worker state')
        time.sleep(.01)


@unittest.skipUnless(BINARY.is_file(), 'build shim-media or set SHIM_MEDIA_BIN')
class Worker(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix='mw-')
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.socket = self.root / 'w.sock'
        self.spool = self.root / 'spool'
        self.cache = self.spool / 'image-cache'
        self.bin = self.root / 'shim-media'
        try:
            os.link(BINARY, self.bin)
        except OSError:
            shutil.copy2(BINARY, self.bin)
        codec = self.root / 'shim-codec'
        codec.write_text(f'#!{sys.executable}\n' + CODEC)
        codec.chmod(0o700)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith('SHIM_MEDIA_')}
        self.args = [self.bin, '--socket', self.socket, '--spool', self.spool]

    @contextmanager
    def running(self, *options):
        with subprocess.Popen([*self.args, *options], env=self.env, stderr=subprocess.PIPE) as proc:
            try:
                eventually(lambda: self.socket.exists() or proc.poll() is not None)
                if proc.poll() is not None:
                    self.fail(proc.stderr.read().decode())
                yield
            finally:
                if proc.poll() is None:
                    proc.terminate()
                try:
                    _, err = proc.communicate(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    raise
                self.assertEqual(proc.returncode, 0, err.decode())
                self.assertFalse(self.socket.exists())

    def request(self, path, body=None, headers=HEADERS, method=None, status=200):
        conn = http.client.HTTPConnection('media', timeout=6)
        try:
            conn.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            conn.sock.settimeout(6)
            conn.sock.connect(str(self.socket))
            conn.request(method or ('GET' if body is None else 'POST'), path, body, headers)
            reply = conn.getresponse()
            data = reply.read()
            self.assertEqual(reply.status, status, data[:256])
            if reply.headers.get_content_type() == 'application/json':
                data = json.loads(data)
            return data, reply.headers
        finally:
            conn.close()

    def health(self, kind='image'):
        return self.request(f'/{kind}/health')[0]

    def post(self, raw, headers=HEADERS, kind='image'):
        jid = self.request(f'/{kind}/v1/jobs', raw, headers, status=202)[0]['id']
        self.assertRegex(jid, '^[0-9a-f]{64}$')
        return f'/{kind}/v1/jobs/{jid}'

    def writes(self, n):
        eventually(lambda: self.health()['disk_cache_writes'] == n)

    def require_disk(self):
        if shutil.disk_usage(self.root).free < 16 * 2**30:
            self.skipTest('persistent cache requires 16 GiB free')

    def test_wire_and_isolation(self):
        raw = b'convert' + bytes(range(256)) * 1025
        remote = {**HEADERS, 'X-Media-Profile': 'remote-ds-v2'}
        with self.running('--image-cache-max-bytes', '0'):
            self.assertEqual(self.request('/image/health')[1]['X-Media-Remote-Images'], '0')
            for path, body in [('/image/v1/jobs', raw), ('/image/v1/lookup/' + key(raw), None)]:
                self.assertEqual(self.request(path, body, remote, status=503)[0]['error'],
                                 'media_url_requires_isolated_worker')
            self.assertEqual(self.health()['upload_bytes'], 0)
            self.request('/image/v1/jobs', raw, {**HEADERS, 'X-Media-Key': '0'*64}, status=400)
            jid = self.post(iter([raw[:1], raw[1:3], raw[3:]]), {**HEADERS, 'X-Media-Key': key(raw)})
            self.assertEqual(self.post(raw), jid)
            self.request(jid, headers={**HEADERS, 'X-Media-Scope': 'b'*64}, status=404)
            data, h = self.request(jid + '?wait=1')
            self.assertEqual(data, raw[::-1])
            self.assertEqual(h['X-Media-Changed'], '1')
            self.assertEqual(self.health()['accepted'], 1)
            self.assertEqual(self.request(self.post(b'bad') + '?wait=1', status=400)[0]['error'], 'invalid_media')
        with self.running('--allow-remote-images'):
            self.assertEqual(self.request('/video/health')[1]['X-Media-Remote-Videos'], '1')
            png = b'\x89PNG\r\n\x1a\n' + bytes(4) + b'IHDR' + bytes.fromhex('0000001800000020')
            self.assertEqual(self.request(self.post(png, remote) + '?wait=1')[0], png[::-1])
            self.assertEqual(self.health()['max_decode_reserved_bytes'], 64*2**20 + 768*16)


    def test_receipt_restart_corruption_and_ownership(self):
        self.require_disk()
        raw = b'native screenshot'
        wire = key(raw)
        lookup = '/image/v1/lookup/' + wire
        skip = '?skip_unchanged=1'
        with self.running():
            old = self.post(raw)
            self.request(old + skip + '&wait=1', status=204)
            self.writes(1)
        with sqlite3.connect(self.cache / 'index-v1.sqlite3') as db:
            row = db.execute('SELECT key,kind,changed,created,charge FROM entries').fetchone()
        self.assertEqual(row[:3], ('r' + wire, 'image-receipt', 0))
        self.assertEqual(row[4], 8192)
        path = self.cache / 'r' / row[0]
        fields = dict(created=row[3], digest=hashlib.sha256(raw).hexdigest(), key=wire,
                      kind='image', mime='image/png', policy='shim-media-v5',
                      profile='kimi-live-v1', scope=SCOPE, size=len(raw), version=1)
        payload = json.dumps(fields, sort_keys=True, separators=(',', ':')).encode()
        self.assertEqual(path.read_bytes(), hashlib.sha256(payload).digest() + payload)
        with self.running():
            self.request(lookup, status=404)
            self.request(lookup + skip, status=204)
            restored = self.post(raw)
            self.assertNotEqual(restored, old)
            self.assertEqual(self.health()['accepted'], 0)
            path.write_bytes(bytes(path.stat().st_size))
            self.request(lookup + skip, status=404)
            self.assertEqual(self.request(restored)[0], raw)
            out = next((self.spool / 'image').glob('job-*/out'))
            out.write_bytes(b'x' * len(raw))
            self.request(restored + skip, status=404)
            fresh = self.post(raw)
            self.assertNotEqual(fresh, restored)
            self.assertEqual(self.request(fresh + '?wait=1')[0], raw)
            self.assertEqual(self.health()['accepted'], 1)
            self.writes(1)

    def test_media_reclaims_one_fifth_and_renews_video(self):
        self.require_disk()
        opts = ('--image-cache-max-bytes', str(10 * 8192))
        video = b'hot-video'
        with self.running(*opts):
            self.request(self.post(video, VIDEO, 'video') + '?wait=1')
            self.writes(1)
            for n in range(9):
                self.request(self.post(f'convert-{n}'.encode()) + '?wait=1')
                self.writes(n + 2)
        with self.running(*opts):
            start = time.time_ns()
            path = '/video/v1/lookup/' + key(video, True)
            self.assertEqual(self.request(path, headers=VIDEO)[0], video)
            self.request(self.post(b'convert-incoming') + '?wait=1')
            self.writes(1)
            h = self.health()
            self.assertEqual(h['disk_cache_bytes'], 8 * 8192)
            for n in range(3):
                self.request('/image/v1/lookup/' + key(f'convert-{n}'.encode()), status=404)
            self.assertEqual(self.request(path, headers=VIDEO)[0], video)
        with sqlite3.connect(self.cache / 'index-v1.sqlite3') as db:
            used, expires = db.execute('SELECT used, expires FROM entries WHERE key=?',
                                       (key(video, True),)).fetchone()
            self.assertGreaterEqual(used, start)
            self.assertEqual(expires - used, 86400 * 10**9)

    def test_blobs_restart_lru_and_truncation(self):
        self.require_disk()
        # Three small entries fit; touching the image makes the video oldest.
        opts = ('--image-cache-max-bytes', str(3 * 8192))
        raw, video = b'convert-a', b'video'
        with self.running(*opts):
            self.request(self.post(raw) + '?wait=1')
            self.writes(1)
            jid = self.post(video, VIDEO, 'video')
            self.assertTrue(jid.endswith(key(video, True, False)))
            self.assertEqual(self.request(jid + '?wait=1')[0], video)
            self.writes(2)
            self.request(self.post(b'native') + '?wait=1')
            self.writes(3)
        with self.running(*opts):
            self.request('/video/v1/lookup/' + key(video, True) + '?skip_unchanged=1',
                         headers=VIDEO, status=204)
            self.assertEqual(self.request('/image/v1/lookup/' + key(raw))[0], raw[::-1])
            restored = self.post(raw)
            self.assertEqual(self.health()['accepted'], 0)
            self.request(self.post(b'native2') + '?wait=1')
            self.writes(1)
            h = self.health()
            self.assertEqual((h['disk_cache_entries'], h['disk_cache_evicted_bytes']), (2, 16384))
            self.request('/video/v1/lookup/' + key(video, True), headers=VIDEO, status=404)
            (self.cache / key(raw)[0] / key(raw)).write_bytes(b'x')
            self.request(restored, status=404)
            self.assertEqual(self.request(self.post(raw) + '?wait=1')[0], raw[::-1])
            self.assertEqual(self.health()['accepted'], 2)


    def test_queue_deadline_cancellation_shutdown(self):
        generic = {**HEADERS, 'X-Media-Profile': 'default'}
        with self.running('--image-workers', '1', '--image-queue', '1', '--image-cache-max-bytes', '0'):
            active = self.post(b'block', generic)
            eventually(lambda: list((self.spool / 'image').glob('job-*/scratch')))
            scratch = next((self.spool / 'image').glob('job-*/scratch'))
            pid = int(scratch.read_text())
            waiting = self.post(b'queued', generic)
            self.request('/image/v1/jobs', b'busy', generic, status=503)
            self.assertEqual(self.request(waiting + '?wait=1', status=503)[0]['error'],
                             'media_queue_timeout')
            self.assertEqual(self.health()['reserved_bytes'], 88 * 2**20)
            self.request(active, headers={**HEADERS, 'X-Media-Scope': 'b'*64}, method='DELETE', status=404)
            self.request(active, method='DELETE', status=204)
            self.request(active + '?wait=1', status=503)
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)
            h = self.health()
            self.assertEqual((h['reserved_bytes'], h['decode_reserved_bytes'], h['running']), (0, 0, 0))
            self.post(b'block2')
            waiting = self.post(b'queued2')
            self.post(b'queued3')
            self.request('/image/v1/jobs', b'busy', status=429)
            self.request(waiting, method='DELETE', status=204)
            self.request(waiting + '?wait=1', status=503)
            eventually(lambda: list((self.spool / 'image').glob('job-*/scratch')))
            pid = int(next((self.spool / 'image').glob('job-*/scratch')).read_text())
        self.assertFalse(list((self.spool / 'image').glob('job-*')))
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_weighted_decode_and_upload_disconnect(self):
        heavy = {**HEADERS, 'Content-Type': 'image/bmp'}
        with self.running('--image-workers', '3', '--image-cache-max-bytes', '0'):
            with socket.socket(socket.AF_UNIX) as client:
                client.connect(str(self.socket))
                client.sendall((f'POST /image/v1/jobs HTTP/1.1\r\nHost: media\r\nContent-Length: 50000\r\n'
                                f'Content-Type: image/png\r\nX-Media-Scope: {SCOPE}\r\n\r\nx').encode())
                eventually(lambda: self.health()['uploading'] == 1)
            eventually(lambda: self.health()['reserved_bytes'] == 0)
            active = self.post(b'block', heavy)
            waiting = self.post(b'second', heavy)
            self.request(waiting, status=202)
            self.assertEqual(self.health()['waiting_for_decode_budget'], 1)
            self.assertEqual(self.health()['decode_reserved_bytes'], 2**31)
            self.assertEqual(self.request(self.post(b'video', VIDEO, 'video') + '?wait=1')[0], b'video')
            self.request(active, method='DELETE', status=204)
            self.assertEqual(self.request(waiting + '?wait=1')[0], b'second')
            self.assertEqual(self.health()['max_decode_reserved_bytes'], 2**31)

    def test_expanded_waiting_slots(self):
        self.env.update(SHIM_MEDIA_IMAGE_CAPACITY='64',SHIM_MEDIA_QUEUE_MULTIPLIER='6')
        with self.running('--image-workers','1','--video-workers','1','--image-cache-max-bytes','0'):
            for kind, count, headers, status in [('image',192,HEADERS,429),
                    ('video',12,VIDEO,429)]:
                self.assertEqual(self.health(kind)['queue_limit'],count)
                for i in range(count+1):
                    self.post(f'block{i}'.encode(),headers,kind)
                self.assertEqual(self.health(kind)['queued'],count)
                self.request(f'/{kind}/v1/jobs',b'overflow',headers,status=status)

    def test_flags_and_cache_fallback(self):
        for env in ({'SHIM_MEDIA_IMAGE_CAPACITY': '32'}, {'SHIM_MEDIA_IMAGE_DECODE_GIB': '64'},
                    {'SHIM_MEDIA_QUEUE_MULTIPLIER': '3'}):
            result = subprocess.run(self.args, env={**self.env, **env}, capture_output=True, timeout=3)
            self.assertNotEqual(result.returncode, 0)
        self.env.update(SHIM_MEDIA_IMAGE_CAPACITY='64', SHIM_MEDIA_IMAGE_DECODE_GIB='32',
                        SHIM_MEDIA_QUEUE_MULTIPLIER='3')
        self.cache.mkdir(parents=True)
        self.cache.chmod(0o755)
        with self.running():
            h = self.health()
            self.assertNotIn('disk_cache_entries', h)
            self.assertEqual((h['workers'], h['queue_limit'], h['decode_budget_bytes']), (64, 96, 32 * 2**30))
            self.assertEqual(self.health('video')['decode_budget_bytes'], 2**31)
            self.assertEqual(self.request(self.post(b'native') + '?wait=1')[0], b'native')
            self.assertNotEqual(subprocess.run([*self.args, '--socket', self.root / 'duplicate.sock'],
                                               env=self.env, capture_output=True, timeout=3).returncode, 0)


    def test_cache_exclusive_across_spools(self):
        with self.running():
            self.assertIn('disk_cache_entries', self.health())
            first = self.socket
            self.socket = self.root / 'worker2.sock'
            try:
                with self.running('--spool', self.root / 'spool2', '--socket', self.socket,
                                  '--image-cache-dir', self.cache):
                    self.assertNotIn('disk_cache_entries', self.health())
                    self.assertEqual(self.request(self.post(b'local') + '?wait=1')[0], b'local')
            finally:
                self.socket = first
            self.assertEqual(self.health()['disk_cache_entries'], 0)
        with self.running('--spool', self.root / 'spool2', '--image-cache-dir', self.cache):
            self.assertIn('disk_cache_entries', self.health())

    def use_codec(self):
        codec = BINARY.with_name('shim-codec')
        if not codec.is_file():
            self.skipTest('requires adjacent shim-codec')
        self.args[0] = BINARY.resolve()
        for name in ('CONVERT', 'IDENTIFY', 'FFMPEG', 'FFPROBE'):
            var = 'SHIM_MEDIA_' + name
            if var in os.environ:
                self.env[var] = os.environ[var]

    def test_real_image(self):
        self.use_codec()
        convert = self.env.get('SHIM_MEDIA_CONVERT', 'convert')
        if not shutil.which(convert) or not shutil.which(self.env.get('SHIM_MEDIA_IDENTIFY', 'identify')):
            self.skipTest('requires ImageMagick')
        raw = subprocess.check_output([convert, '-size', '32x24', 'xc:blue', 'png:-'])
        with self.running('--allow-remote-images'):
            jid = self.post(raw)
            self.assertEqual(self.request(jid + '?wait=1')[0], raw)
            self.request(jid + '?skip_unchanged=1', status=204)
            remote = {**HEADERS, 'X-Media-Profile': 'remote-ds-v2'}
            clean, h = self.request(self.post(raw + b'trailing-marker', remote) + '?wait=1')
            self.assertNotIn(b'trailing-marker', clean)
            self.assertEqual(h['X-Media-Changed'], '1')
            self.assertIn(h['Content-Type'], ('image/jpeg', 'image/png'))
            self.assertEqual(self.health()['converted'], 1)
        if shutil.disk_usage(self.root).free >= 16 * 2**30:
            with self.running():
                self.request('/image/v1/lookup/' + key(raw) + '?skip_unchanged=1', status=204)
                self.assertEqual(self.request(self.post(raw))[0], raw)
                self.assertEqual(self.health()['accepted'], 0)

    def real_clip(self):
        self.use_codec()
        ffmpeg = self.env.get('SHIM_MEDIA_FFMPEG', 'ffmpeg')
        if not shutil.which(ffmpeg) or not shutil.which(self.env.get('SHIM_MEDIA_FFPROBE', 'ffprobe')):
            self.skipTest('requires ffmpeg and ffprobe')
        clip = self.root / 'test.mp4'
        subprocess.run([ffmpeg, '-v', 'error', '-f', 'lavfi', '-i', 'color=blue:s=128x96:r=4:d=1',
                        '-c:v', 'libx264', '-threads', '1', clip], check=True, timeout=10)
        return clip.read_bytes()

    def test_real_video(self):
        raw = self.real_clip()
        with self.running():
            jid = self.post(raw, VIDEO, 'video')
            self.assertEqual(self.request(jid + '?wait=1')[0], raw)
            self.request(jid + '?skip_unchanged=1', status=204)
        if shutil.disk_usage(self.root).free >= 16 * 2**30:
            with self.running():
                self.assertEqual(self.request('/video/v1/lookup/' + key(raw, True), headers=VIDEO)[0], raw)
                self.assertEqual(self.health('video')['accepted'], 0)

    def test_real_frame_extraction(self):
        raw = self.real_clip()
        with self.running():
            frames = {**VIDEO, 'X-Media-Profile': 'video-frames-v1'}
            data, h = self.request(self.post(raw, frames, 'video') + '?wait=1')
            self.assertEqual(h['Content-Type'], 'application/vnd.shim.frames+json')
            self.assertTrue(json.loads(data))

    def test_old_index_migration_and_renewal(self):
        self.require_disk()
        self.cache.mkdir(mode=0o700, parents=True)
        index = self.cache / 'index-v1.sqlite3'
        raw = b'convert-old'
        wire = key(raw)
        lookup = '/image/v1/lookup/' + wire
        with sqlite3.connect(index) as db:
            db.execute('''CREATE TABLE entries(key TEXT PRIMARY KEY, scope TEXT NOT NULL,
                profile TEXT NOT NULL, source_mime TEXT NOT NULL, mime TEXT NOT NULL,
                size INTEGER NOT NULL, charge INTEGER NOT NULL, expires INTEGER NOT NULL,
                used INTEGER NOT NULL)''')
            db.execute('INSERT INTO entries VALUES(?,?,?,?,?,?,?,?,?)',
                       (wire, SCOPE, 'kimi-live-v1', 'image/png', 'image/png', len(raw), 8192,
                        time.time_ns() + 10**12, time.time_ns()))
        blob = self.cache / wire[0] / wire
        blob.parent.mkdir()
        blob.write_bytes(raw)
        with self.running():
            self.request(lookup, status=404)  # unversioned rows are never trusted
            self.assertEqual(self.request(self.post(raw) + '?wait=1')[0], raw[::-1])
            self.writes(1)
        with sqlite3.connect(index) as db:
            created, = db.execute('SELECT created FROM entries').fetchone()
            db.execute('UPDATE entries SET expires=?', (time.time_ns() + 10**10,))
        with self.running():
            self.assertEqual(self.request(lookup)[0], raw[::-1])
        with sqlite3.connect(index) as db:
            self.assertEqual(db.execute('SELECT created,expires-used FROM entries').fetchone(),
                             (created, 86400 * 10**9))
            db.execute('UPDATE entries SET expires=0')
        with self.running():
            self.request(lookup, status=404)
            eventually(lambda: self.health()['disk_cache_entries'] == 0)
            self.assertFalse(blob.exists())

    def test_overlapping_submissions_and_shutdown(self):
        from concurrent.futures import ThreadPoolExecutor
        raw = b'block-shared'
        with self.running('--image-workers', '4'):
            with ThreadPoolExecutor(max_workers=8) as pool:
                jobs = list(pool.map(self.post, [raw] * 8))
            self.assertEqual(len(set(jobs)), 1)
            self.assertEqual(self.health()['accepted'], 1)
            self.assertEqual(self.health()['reused'], 7)
            self.assertEqual(self.health()['reserved_bytes'], len(raw))
            self.assertEqual(self.request(jobs[0], status=202)[0], {'state': 'working'})
            # Keep an upload and a waiting reader connected through SIGTERM.
            for msg in [f'GET {jobs[0]}?wait=1 HTTP/1.1\r\n',
                        'POST /image/v1/jobs HTTP/1.1\r\nContent-Type: image/png\r\nContent-Length: 100\r\n']:
                client = socket.socket(socket.AF_UNIX)
                self.addCleanup(client.close)
                client.connect(str(self.socket))
                client.sendall((msg + f'Host: media\r\nX-Media-Scope: {SCOPE}\r\n\r\n').encode())
            eventually(lambda: self.health()['uploading'] == 1)
        self.assertFalse(list(self.spool.glob('*/job-*')))

    def test_deepseek_source_admission(self):
        headers = {**HEADERS, 'X-Media-Profile': 'deepseek'}
        huge = b'\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR' + (10001).to_bytes(4, 'big') * 2
        with self.running():
            for body, status, code in [(b'bad', 400, 'invalid_media'),
                                       (huge, 413, 'media_source_pixels_exceeded')]:
                self.assertEqual(self.request('/image/v1/jobs', body, headers, status=status)[0]['error'], code)
            h = self.health()
            self.assertEqual((h['accepted'], h['reserved_bytes'], h['uploading']), (0, 0, 0))

if __name__ == '__main__':
    unittest.main()
