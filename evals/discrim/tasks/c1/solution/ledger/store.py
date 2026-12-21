"""Append-only, in-memory event store.

Invariants (projections and persistence rely on these):

1. Versions inside a stream are contiguous and start at 1.
2. Every stored event gets a global position; positions start at 1 and
   increase by exactly 1 per stored event, in append order.
3. The store never shares mutable state with its callers: anything handed
   in is copied on the way in, anything handed out is a copy (deep, so
   nested containers are not shared either).
4. append() is all-or-nothing: if it raises, the store is unchanged.
"""
import copy
from collections import namedtuple

StoredEvent = namedtuple("StoredEvent", "stream version position event")


class ConcurrencyError(Exception):
    """expected_version did not match the stream's current version."""


class EventStore:
    def __init__(self):
        self._streams = {}   # stream -> list[StoredEvent], version order
        self._log = []       # every StoredEvent, position order
        self._snapshots = {}  # stream -> {version: state}

    def save_snapshot(self, stream, version, state):
        """Store `state` as the snapshot of `stream` at `version` (replaces an existing one)."""
        if not isinstance(version, int) or version < 1 or version > self.version(stream):
            raise ValueError(f"{stream}: no event at version {version!r}")
        if not isinstance(state, dict):
            raise TypeError("snapshot state must be a dict")
        self._snapshots.setdefault(stream, {})[version] = copy.deepcopy(state)

    def latest_snapshot(self, stream, max_version=None):
        """(version, state) of the newest snapshot with version <= max_version, or None."""
        snaps = self._snapshots.get(stream, {})
        versions = [v for v in snaps if max_version is None or v <= max_version]
        if not versions:
            return None
        v = max(versions)
        return v, copy.deepcopy(snaps[v])

    def version(self, stream):
        """Version of the last event in `stream` (0 if the stream is empty)."""
        return len(self._streams.get(stream, ()))

    def streams(self):
        return sorted(self._streams)

    def append(self, stream, events, expected_version):
        """Append events to `stream`; returns the new stream version."""
        events = list(events)
        current = self.version(stream)
        if expected_version != current:
            raise ConcurrencyError(
                f"{stream}: expected version {expected_version}, store has {current}")
        if not events:
            return current
        batch = []
        for i, ev in enumerate(events, start=1):
            if not hasattr(type(ev), "type_name"):
                raise TypeError(f"not a registered event: {ev!r}")
            batch.append(StoredEvent(stream, current + i, len(self._log) + i,
                                     copy.deepcopy(ev)))
        self._streams.setdefault(stream, []).extend(batch)
        self._log.extend(batch)
        return current + len(batch)

    def read(self, stream, from_version=1):
        """Events of one stream with version >= from_version, oldest first."""
        if from_version < 1:
            raise ValueError("from_version starts at 1")
        return list(self._streams.get(stream, ())[from_version - 1:])

    def all(self, from_position=1):
        """Every stored event with position >= from_position, in position order."""
        if from_position < 1:
            raise ValueError("from_position starts at 1")
        return list(self._log[from_position - 1:])

    def _restore(self, stored):
        """Re-insert an already stored event (persistence.loads), checking invariants 1 and 2."""
        if stored.position != len(self._log) + 1:
            raise ValueError(f"position {stored.position} out of order")
        if stored.version != self.version(stored.stream) + 1:
            raise ValueError(f"{stored.stream}: version {stored.version} out of order")
        self._streams.setdefault(stored.stream, []).append(stored)
        self._log.append(stored)
