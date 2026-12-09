"""CPU regression for the real remote codec. Inputs contain only synthetic pixels."""
from io import BytesIO
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from PIL import Image, PngImagePlugin


def main():
    marker = b'private-test-metadata-marker'
    with TemporaryDirectory() as tmp:
        folder = Path(tmp)
        src, dst = folder / 'upload', folder / 'result'

        def convert(data, mime):
            src.write_bytes(data)
            dst.unlink(missing_ok=True)
            result = subprocess.run([sys.executable, '-B', '-m', 'shim_media.codec',
                'image', mime, str(src), str(dst), str(folder), '--profile', 'remote-image-v1'],
                capture_output=True, check=True, text=True, timeout=15)
            return json.loads(result.stdout)

        for fmt in ('PNG', 'JPEG', 'GIF', 'WEBP'):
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
    print('4 static formats sanitized; animation, MIME mismatch, truncation and non-image rejected')


if __name__ == '__main__':
    main()
