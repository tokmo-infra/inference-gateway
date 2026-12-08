"""Include the standalone history rehearsal in the Rust-enabled pytest job."""
import os
from pathlib import Path
import subprocess
import sys

import pytest


@pytest.mark.skipif(not os.environ.get("RUST_SHIM_BINARY"), reason="Rust HTTP fixture needs a built gateway")
def test_legacy_history_cutover():
    fixture = Path(__file__).with_name("fixtures") / "history_cutover_smoke.py"
    subprocess.run([sys.executable, "-B", str(fixture), os.environ["RUST_SHIM_BINARY"]], check=True, timeout=90)
