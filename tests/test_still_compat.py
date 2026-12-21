"""Synthetic still-image regressions; never use production photos in fixtures."""
from io import BytesIO
import base64
import json, os, subprocess
from pathlib import Path
import pytest
from PIL import Image

class MediaError(ValueError): pass

def still(mime, src, dst, profile):
    codec = os.environ.get('SHIM_CODEC_BIN') or Path(os.environ.get('RUST_SHIM_BINARY') or 'target/debug/tokmo-gateway').with_name('shim-codec')
    result = json.loads(subprocess.check_output([codec, 'image', mime, src, dst, str(dst)+'.tmp', '--profile', profile],timeout=65))
    if 'error' in result:
        raise MediaError(result['error'])
    return result['mime'], result['changed']

def mpo(gain_map):
    rgb = Image.new('RGB', (64, 48), 'red')
    aux = Image.new('L', (32, 24), 0)
    buf = BytesIO()
    rgb.save(buf, 'MPO', save_all=True, append_images=[aux])
    data = buf.getvalue()
    if not gain_map:
        return data
    # Insert the XMP into the auxiliary JPEG, updating the MP entry length.
    start = data.index(b'\xff\xd8', 2)
    xmp = (b'http://ns.adobe.com/xap/1.0/\0<rdf:Description '
           b'xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:Version="1.0"/>')
    marker = b'\xff\xe1' + (len(xmp) + 2).to_bytes(2, 'big') + xmp
    size = len(data) - start
    header = data[:start].replace(size.to_bytes(4, 'little'), (size+len(marker)).to_bytes(4, 'little'), 1)
    return header + data[start:start+2] + marker + data[start+2:]


@pytest.mark.parametrize('profile', ['deepseek', 'kimi-live-v1', 'glm-image-v1',
                                     'remote-ds-v2', 'remote-kimi-v2', 'remote-glm-v2'])
def test_gain_map_only_extracts_primary(tmp_path, profile):
    src, dst = tmp_path/'src', tmp_path/'dst'
    src.write_bytes(mpo(False))
    with pytest.raises(MediaError, match='invalid_media'):
        still('image/jpeg', src, dst, profile)
    src.write_bytes(mpo(True))
    mime, changed = still('image/jpeg', src, dst, profile)
    assert changed and mime in ('image/jpeg', 'image/png')
    with Image.open(dst) as result:
        assert result.size == (64, 48) and 'mp' not in result.info
        assert result.convert('RGB').getpixel((30, 24))[0] > 240


@pytest.mark.parametrize('fmt', ['PNG', 'WEBP', 'AVIF', 'GIF'])
@pytest.mark.parametrize('n, expected', [(5, [0]), (6, [0, 1, 3, 4, 5]), (9, [0, 2, 4, 6, 8])])
def test_animation_sample_positions(tmp_path, fmt, n, expected):
    src, dst = tmp_path/'src', tmp_path/'dst'
    frames = [Image.new('RGB', (64, 64), (i * 27, 30, 110)) for i in range(n)]
    frames[0].save(src, fmt, save_all=True, append_images=frames[1:], duration=100, lossless=True)
    mime, changed = still('image/'+fmt.lower(), src, dst, 'remote-glm-v2')
    assert changed
    if n <= 5:
        assert mime in ('image/jpeg', 'image/png')
        images = [dst.read_bytes()]
    else:
        assert mime == 'application/vnd.shim.images+json'
        images = [base64.b64decode(x.split(',', 1)[1]) for x in json.loads(dst.read_bytes())]
    for data, index in zip(images, expected, strict=True):
        with Image.open(BytesIO(data)) as im:
            assert getattr(im, 'n_frames', 1) == 1
            assert abs(im.convert('RGB').getpixel((32, 32))[0] - index * 27) < 12
