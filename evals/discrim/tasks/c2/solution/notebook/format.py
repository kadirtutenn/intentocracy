"""On-disk container format.

A file is a header line followed by the body:

    NBK/<version> <crc>\\n<body>

<body> is the payload serialised by _body(): JSON with sort_keys=True,
separators=(",", ":") and ensure_ascii=False. <crc> is zlib.crc32 of the
UTF-8 encoded body, as 8 lowercase hex digits.

A file is canonical when it is exactly what encode() produces. For any
canonical file at CURRENT_VERSION, files.dumps(files.loads(text)) == text.

Version history:
    1  notes are [id, title, body, created] arrays
    2  notes are objects and gain "pinned"
    3  "created" (epoch seconds) becomes "created_at" (ISO-8601 UTC), notes gain "tags"
"""
import json
import zlib

MAGIC = "NBK"
CURRENT_VERSION = 3


class FormatError(Exception):
    pass


class CorruptFile(FormatError):
    pass


class UnsupportedVersion(FormatError):
    pass


def _body(payload):
    return json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def _crc(body):
    return format(zlib.crc32(body.encode("utf-8")) & 0xFFFFFFFF, "08x")


def encode(payload, version=CURRENT_VERSION):
    body = _body(payload)
    return f"{MAGIC}/{version} {_crc(body)}\n{body}"


def decode(text):
    """Return (version, payload). Raises CorruptFile / UnsupportedVersion."""
    header, sep, body = text.partition("\n")
    if not sep:
        raise CorruptFile("missing header line")
    try:
        tag, crc = header.split(" ")
        magic, version = tag.split("/")
        version = int(version)
    except ValueError:
        raise CorruptFile(f"bad header {header!r}") from None
    if magic != MAGIC:
        raise CorruptFile(f"not a notebook file (magic {magic!r})")
    if not 1 <= version <= CURRENT_VERSION:
        raise UnsupportedVersion(f"version {version} (this build reads 1..{CURRENT_VERSION})")
    if _crc(body) != crc:
        raise CorruptFile("checksum mismatch")
    try:
        payload = json.loads(body)
    except ValueError as exc:
        raise CorruptFile(f"bad body: {exc}") from None
    return version, payload
