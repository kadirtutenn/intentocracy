import os
import subprocess
from pathlib import Path

import pytest

from intentocracy import sandbox

pytestmark = pytest.mark.skipif(not sandbox.available(), reason="macOS sandbox-exec not available")


def sh(cmd, workdir, write):
    return subprocess.run(sandbox.wrap(["/bin/sh", "-c", cmd], "opencode", workdir, write), capture_output=True, text=True)


def test_write_mandate_confined_to_workdir(tmp_path):
    work = Path(os.path.expanduser("~/.intentocracy-sbx-test")) / "work"
    work.mkdir(parents=True, exist_ok=True)
    try:
        assert sh(f"echo ok > {work}/a.txt", work, True).returncode == 0
        assert sh(f"echo x > {work.parent}/escape.txt", work, True).returncode != 0
        assert sh("echo x > /tmp/intentocracy-sbx-escape.txt", work, True).returncode != 0
        assert not Path("/tmp/intentocracy-sbx-escape.txt").exists()
    finally:
        subprocess.run(["rm", "-rf", str(work.parent)])


def test_read_mandate_cannot_write_workdir(tmp_path):
    work = Path(os.path.expanduser("~/.intentocracy-sbx-test2"))
    work.mkdir(exist_ok=True)
    try:
        assert sh(f"echo x > {work}/a.txt", work, False).returncode != 0
        assert sh(f"cat /etc/hosts > /dev/null", work, False).returncode == 0  # reading is fine
    finally:
        subprocess.run(["rm", "-rf", str(work)])


def test_profile_uses_real_paths(tmp_path):
    assert "/private/tmp" in sandbox.profile("agy", Path("/tmp/x"), True)


def test_default_deny_outside_home():
    shared = Path("/Users/Shared/itc-sbx-test")
    shared.mkdir(exist_ok=True)
    try:
        assert sh(f"echo x > {shared}/a.txt", shared, False).returncode != 0  # read mandate, project outside $HOME
        assert sh(f"echo x > {shared}/a.txt", shared, True).returncode == 0
        assert sh("echo x > /Users/Shared/itc-escape.txt", shared, True).returncode != 0
    finally:
        subprocess.run(["rm", "-rf", str(shared), "/Users/Shared/itc-escape.txt"])
