"""Payload migrations.

MIGRATIONS[n] turns a version-n payload into a version-(n+1) payload, and
upgrade() applies them in sequence up to CURRENT_VERSION.

Rules for every migration:
  * pure: it returns a new payload and never mutates its argument (callers
    keep using the original payload, e.g. files.load() for the .bak copy);
  * one step: a migration knows versions n and n+1 and nothing else, so a
    file of any older version reaches the current one through the chain.
"""
from .format import CURRENT_VERSION, UnsupportedVersion
from .model import epoch_to_iso


def _v1_to_v2(payload):
    # v1: {"name": str, "notes": [[id, title, body, created], ...]}
    return {
        "name": payload["name"],
        "notes": [
            {"id": nid, "title": title, "body": body, "pinned": False, "created": created}
            for nid, title, body, created in payload["notes"]
        ],
    }


def _v2_to_v3(payload):
    # v3: "created" epoch seconds -> "created_at" ISO-8601 UTC, notes gain "tags"
    notes = []
    for note in payload["notes"]:
        new = {k: v for k, v in note.items() if k != "created"}
        new["created_at"] = epoch_to_iso(note["created"])
        new["tags"] = []
        notes.append(new)
    return {**payload, "notes": notes}


MIGRATIONS = {1: _v1_to_v2, 2: _v2_to_v3}


def upgrade(payload, version):
    """Bring a version-`version` payload up to CURRENT_VERSION."""
    if not 1 <= version <= CURRENT_VERSION:
        raise UnsupportedVersion(f"version {version}")
    for step in range(version, CURRENT_VERSION):
        payload = MIGRATIONS[step](payload)
    return payload
