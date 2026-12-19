"""Reading and writing notebook files."""
import os

from .format import CURRENT_VERSION, encode, decode
from .migrations import upgrade
from .model import Notebook


def dumps(notebook):
    """Canonical text of `notebook` at CURRENT_VERSION."""
    return encode(notebook.to_dict(), CURRENT_VERSION)


def loads(text):
    """Parse a file of any supported version."""
    version, payload = decode(text)
    return Notebook.from_dict(upgrade(payload, version))


def save(notebook, path):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8", newline="") as fh:
        fh.write(dumps(notebook))
    os.replace(tmp, path)


def load(path):
    """Load `path`; files from an older version are upgraded in memory and the
    original payload is kept next to it, re-encoded at its own version, as
    <path>.v<N>.bak (written once)."""
    with open(path, encoding="utf-8", newline="") as fh:
        text = fh.read()
    version, payload = decode(text)
    notebook = Notebook.from_dict(upgrade(payload, version))
    if version < CURRENT_VERSION:
        backup = f"{path}.v{version}.bak"
        if not os.path.exists(backup):
            with open(backup, "w", encoding="utf-8", newline="") as fh:
                fh.write(encode(payload, version))
    return notebook
