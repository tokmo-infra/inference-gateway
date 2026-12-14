"""CPU regression for the real remote codec. Inputs contain only synthetic pixels."""
from io import BytesIO
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from PIL import Image, PngImagePlugin
import pillow_heif
from imageio_ffmpeg import get_ffmpeg_exe


def main():
    pillow_heif.register_heif_opener()
    marker = b'private-test-metadata-marker'
    with TemporaryDirectory() as tmp:
        folder = Path(tmp)
        src, dst = folder / 'upload', folder / 'result'

        def convert(data, mime, profile='remote-ds-v2', kind='image'):
            src.write_bytes(data)
            dst.unlink(missing_ok=True)
            result = subprocess.run([sys.executable, '-B', '-m', 'shim_media.codec',
                kind, mime, str(src), str(dst), str(folder/'scratch'), '--profile', profile],
                capture_output=True, check=True, text=True, timeout=90)
            return json.loads(result.stdout)

        for fmt in ('PNG', 'JPEG', 'GIF', 'WEBP', 'BMP', 'HEIF', 'AVIF'):
            img = Image.new('RGBA' if fmt == 'PNG' else 'RGB', (100, 100), 'red')
            if fmt == 'PNG':
                img.putpixel((0, 0), (0, 0, 0, 0))
            meta = PngImagePlugin.PngInfo()
            meta.add_text('Comment', marker.decode())
            options = {'pnginfo': meta} if fmt == 'PNG' else {}
            if fmt == 'JPEG':
                exif = Image.Exif()
                exif[270] = marker.decode()
                options = {'exif': exif, 'icc_profile': marker}
            buf = BytesIO()
            img.save(buf, fmt, **options)
            result = convert(buf.getvalue() + marker, 'image/' + fmt.lower())
            assert result['changed'] is True and result['mime'] in {'image/png', 'image/jpeg'}, result
            assert marker not in dst.read_bytes() and dst.stat().st_size <= 4 * 1024**2
            with Image.open(dst) as clean:
                clean.load()
                assert clean.size == (100, 100) and not clean.getexif() and not clean.info.get('icc_profile')
                assert 'image/' + clean.format.lower() == result['mime']
                assert clean.convert('RGB').getpixel((50, 50))[0] > 240
                if fmt == 'PNG':
                    assert clean.convert('RGBA').getpixel((0, 0))[3] == 0

        frames = [Image.new('RGB', (30, 30), color) for color in ('red', 'blue')]
        buf = BytesIO()
        frames[0].save(buf, 'GIF', save_all=True, append_images=frames[1:])
        for data, mime in ((buf.getvalue(), 'image/gif'), (buf.getvalue(), 'image/png'),
                           (b'GIF89a', 'image/gif'), (b'not an image', 'image/jpeg')):
            result = convert(data, mime)
            assert 'error' in result and not dst.exists(), result
        big = BytesIO(); Image.new('RGB', (6001, 4000), 'green').save(big, 'PNG')
        for profile in ('remote-ds-v2', 'remote-kimi-v2', 'remote-glm-v2'):
            assert convert(big.getvalue(), 'image/png', profile).get('changed') is True
        for fmt in ('GIF','WEBP'):
            import shutil
            shutil.rmtree(folder/'scratch', ignore_errors=True)
            buf=BytesIO(); frames[0].save(buf, fmt, save_all=True, append_images=frames[1:], duration=[1000,1000], loop=0)
            r=convert(buf.getvalue(), 'image/'+fmt.lower(), 'remote-kimi-animation-v2','video')
            assert r=={'mime':'video/mp4','changed':True}, r
            for sec,index in [('0.2',0),('1.6',2)]:
                raw=subprocess.check_output([get_ffmpeg_exe(),'-loglevel','error','-ss',sec,'-i',str(dst),'-frames:v','1','-vf','scale=1:1','-pix_fmt','rgb24','-f','rawvideo','pipe:1'])
                assert len(raw)==3 and raw[index]>180 and raw[2-index]<70, (fmt,sec,raw)
    print('static formats, metadata stripping, model pixel budgets and first/last animation frames passed')


if __name__ == '__main__':
    main()
