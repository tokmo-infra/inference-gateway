from argparse import Namespace
import os
import subprocess
import sys

import pytest

from shim_media.media_service import Service, DEEPSEEK_DECODE_MEMORY


@pytest.mark.parametrize('size', [16, 32, 64])
def test_capacity_is_scoped_to_expanded_image_workers(tmp_path, size):
    for kind, slots in [('image', 64), ('image', 16), ('video', 64)]:
        cfg = Namespace(kind=kind, workers=4, queue=2, image_capacity=slots,
                        image_decode_gib=size, reference_video=False)
        svc = Service(cfg, tmp_path)
        expected = size << 30 if kind == 'image' and slots == 64 else DEEPSEEK_DECODE_MEMORY
        assert svc.decode_budget == expected


@pytest.mark.parametrize('slots, size', [('64', '128'), ('16', '32'), ('64', '-1')])
def test_invalid_decode_limits_fail_before_startup(tmp_path, slots, size):
    env = dict(os.environ, SHIM_MEDIA_IMAGE_CAPACITY=slots,
               SHIM_MEDIA_IMAGE_DECODE_GIB=size, SHIM_MEDIA_QUEUE_MULTIPLIER='1')
    result = subprocess.run([sys.executable, '-m', 'shim_media.media_service',
                             '--socket', str(tmp_path / 'sock'), '--spool', str(tmp_path / 'spool')],
                            capture_output=True, timeout=10, env=env)
    assert result.returncode == 2 and b'image decode pool' in result.stderr
    assert not (tmp_path / 'spool').exists()
