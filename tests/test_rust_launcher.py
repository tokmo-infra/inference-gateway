"""Listener selection must not resurrect an old Python launcher."""
from pathlib import Path
import subprocess


def test_launch_modes_and_stale_units(tmp_path):
    launch = Path(__file__).resolve().parents[1] / "scripts/start-shim"
    binary = tmp_path / "bin/tokmo-gateway"
    binary.parent.mkdir()
    binary.write_text('#!/bin/sh\necho "${SHIM_REQUIRE_UNIFIED_INGRESS:-0}:$*"\n')
    binary.chmod(0o755)
    def run(*args, **env):
        return subprocess.run([launch, *args], env={"SHIM_HOME": str(tmp_path), **env},
                              capture_output=True, text=True)
    assert run().stdout.strip() == "1:"
    assert run("--binding-only").stdout.strip() == "0:"
    assert run("--wait-primary-standby").stdout.strip() == "1:--wait-primary-standby"
    assert run(SHIM_IMPLEMENTATION="python").returncode == 2
    assert run(SHIM_INGRESS_IMPLEMENTATION="legacy", SHIM_LEGACY_ENTRYPOINT="/bin/true").returncode == 2
