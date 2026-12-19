# Add snapshots to the `ledger` event store

The repository contains `ledger/`, a small event-sourced bank account model:
`events.py` (event types and their registry), `store.py` (the in-memory
event store), `account.py` (the `Account` aggregate) and `persistence.py`
(JSON-lines save/load). Read the module docstrings first: the invariants
documented in `store.py` and the file layout documented in `persistence.py`
are part of this task.

Replaying a long stream on every `Account.load` is too slow, so add
snapshots.

## Store

1. `EventStore.save_snapshot(stream, version, state)` stores `state` (a
   JSON-compatible `dict`) as the snapshot of `stream` at `version`. It
   raises `ValueError` if `version` is smaller than 1 or greater than the
   current version of `stream`. Saving a snapshot at a version that already
   has one replaces it. A stream may have several snapshots.
2. `EventStore.latest_snapshot(stream, max_version=None)` returns
   `(version, state)` for the snapshot of `stream` with the highest version
   that is `<= max_version` (any version when `max_version` is `None`), or
   `None` if there is no such snapshot.
3. Snapshots are not events: they get no global position, never appear in
   `read()` or `all()`, and do not change `version()`. Positions of events
   appended after a snapshot continue exactly as before.
4. Invariant 3 of `store.py` applies to snapshot state as well, including
   nested containers inside the state.

## Account

5. `Account.snapshot(store)` saves the account's current state as a snapshot
   at `self.version`. It raises `AccountError` if the account has pending
   (unsaved) events or no stored events yet. The state is a dict with exactly
   these keys: `"owner"`, `"overdraft_limit"`, `"balance"`, `"is_open"`,
   `"close_reason"`.
6. `Account.load(store, account_id, use_snapshots=True)`: when
   `use_snapshots` is true and the stream has a snapshot, the account state is
   taken from the latest snapshot (it is not recomputed from the events at or
   below the snapshot version) and only events with a greater version are
   applied. With `use_snapshots=False` every event is replayed and snapshots
   are ignored. An account loaded from a snapshot must be indistinguishable
   from one loaded by full replay: same attributes (including `version`), and
   further commands, `save()` and its optimistic concurrency check behave the
   same.

## Persistence

7. `persistence.dumps`/`save` write snapshots and `loads`/`load` restore them.
8. Files written by the current code must keep loading, and a store that has
   no snapshots must still be written byte-for-byte exactly as today
   (format 1), so older readers can open it.
9. A store with at least one snapshot is written with the header line
   `{"format":2}`, followed by the event lines exactly as in format 1, followed
   by one line per snapshot, ordered by stream name and then version:
   `{"snapshot":{"state":{...},"stream":s,"version":v}}` (same `sort_keys` and
   compact separators as every other line). `dumps(loads(text)) == text` must
   hold for such files.
10. `loads` accepts format 1 and format 2 and raises `ValueError` for any other
    format, and for a snapshot whose version is greater than the number of
    events of its stream in the file.

Do not change any other existing behaviour; every invariant documented in
`store.py` must still hold.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
