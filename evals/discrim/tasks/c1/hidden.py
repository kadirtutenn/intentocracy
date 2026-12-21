"""Hidden verdict for c1 (ledger snapshots)."""
import signal
import sys
import traceback

signal.alarm(30)
N = 0


def check(cond, msg):
    global N
    N += 1
    if not cond:
        print(f"FAIL [{N}]: {msg}")
        sys.exit(1)


def raises(exc, fn, *a, **kw):
    try:
        fn(*a, **kw)
    except exc:
        return True
    except Exception:
        return False
    return False


OLD_FILE = ('{"format":1}\n{"data":{"overdraft_limit":50,"owner":"ann"},"position":1,"stream":"acc-1","type":"opened","version":1}\n{"data":{"amount":200},"position":2,"stream":"acc-1","type":"deposited","version":2}\n{"data":{"overdraft_limit":0,"owner":"bob"},"position":3,"stream":"acc-2","type":"opened","version":1}\n{"data":{"amount":10},"position":4,"stream":"acc-2","type":"deposited","version":2}\n{"data":{"amount":230},"position":5,"stream":"acc-1","type":"withdrawn","version":3}\n{"data":{"amount":10},"position":6,"stream":"acc-2","type":"withdrawn","version":3}\n{"data":{"reason":"moved"},"position":7,"stream":"acc-2","type":"closed","version":4}\n{"data":{"amount":30},"position":8,"stream":"acc-1","type":"deposited","version":4}\n')

ATTRS = ("id", "owner", "overdraft_limit", "balance", "is_open", "close_reason", "version")


def attrs(acc):
    return tuple(getattr(acc, a) for a in ATTRS)


def main():
    from ledger import EventStore, Account, AccountError, ConcurrencyError
    from ledger import persistence

    # --- backward compatibility with format 1 ------------------------------
    old = persistence.loads(OLD_FILE)
    a1 = Account.load(old, "acc-1")
    check(attrs(a1) == ("acc-1", "ann", 50, 0, True, None, 4), f"format-1 acc-1 replay {attrs(a1)}")
    a2 = Account.load(old, "acc-2")
    check(attrs(a2) == ("acc-2", "bob", 0, 0, False, "moved", 4), f"format-1 acc-2 replay {attrs(a2)}")
    check(persistence.dumps(old) == OLD_FILE, "store without snapshots must be written byte-identical (format 1)")

    # --- store-level snapshot API ------------------------------------------
    s = EventStore()
    acc = Account("x")
    acc.open("xena", overdraft_limit=20)
    acc.deposit(10)
    acc.save(s)
    check(s.latest_snapshot("x") is None, "latest_snapshot is None without snapshots")
    check(raises(ValueError, s.save_snapshot, "x", 0, {}), "version 0 must raise ValueError")
    check(raises(ValueError, s.save_snapshot, "x", 3, {}), "version beyond stream must raise ValueError")
    check(raises(ValueError, s.save_snapshot, "nope", 1, {}), "snapshot of empty stream must raise ValueError")
    nested = {"k": [1, 2], "inner": {"z": 1}}
    s.save_snapshot("x", 1, nested)
    nested["k"].append(3)
    nested["inner"]["z"] = 99
    got = s.latest_snapshot("x")
    check(got == (1, {"k": [1, 2], "inner": {"z": 1}}), f"state must be deep-copied on the way in: {got}")
    got[1]["k"].append(4)
    check(s.latest_snapshot("x")[1]["k"] == [1, 2], "state must be deep-copied on the way out")
    check(s.version("x") == 2 and len(s.read("x")) == 2 and len(s.all()) == 2,
          "snapshots must not be events / change version")
    s.save_snapshot("x", 2, {"v": 2})
    check(s.latest_snapshot("x") == (2, {"v": 2}), "latest picks highest version")
    check(s.latest_snapshot("x", max_version=1)[0] == 1, "max_version respected")
    check(s.latest_snapshot("x", max_version=0) is None, "max_version below all snapshots -> None")
    s.save_snapshot("x", 1, {"v": "one"})
    check(s.latest_snapshot("x", max_version=1) == (1, {"v": "one"}), "same version replaces")
    acc.deposit(1)
    acc.save(s)
    check([e.position for e in s.all()] == [1, 2, 3], "positions stay contiguous after snapshots")

    # --- Account.snapshot ---------------------------------------------------
    s = EventStore()
    acc = Account("acc")
    check(raises(AccountError, acc.snapshot, s), "snapshot with no stored events -> AccountError")
    acc.open("olga", overdraft_limit=100)
    check(raises(AccountError, acc.snapshot, s), "snapshot with pending events -> AccountError")
    acc.deposit(40)
    acc.withdraw(90)
    acc.save(s)
    acc.snapshot(s)
    v, state = s.latest_snapshot("acc")
    check(v == 3, f"snapshot version must be account version, got {v}")
    check(set(state) == {"owner", "overdraft_limit", "balance", "is_open", "close_reason"},
          f"state keys {sorted(state)}")
    check(state == {"owner": "olga", "overdraft_limit": 100, "balance": -50,
                    "is_open": True, "close_reason": None}, f"state content {state}")

    # --- loading from snapshot equals full replay ---------------------------
    acc.deposit(25)
    acc.save(s)
    fast = Account.load(s, "acc")
    full = Account.load(s, "acc", use_snapshots=False)
    check(attrs(fast) == attrs(full) == ("acc", "olga", 100, -25, True, None, 4),
          f"snapshot load {attrs(fast)} vs replay {attrs(full)}")
    fast.withdraw(70)   # needs overdraft_limit restored
    check(fast.save(s) == 5, "save after snapshot load uses the right expected version")
    full.deposit(1)
    check(raises(ConcurrencyError, full.save, s), "stale account must still hit ConcurrencyError")
    reloaded = Account.load(s, "acc")
    check(raises(AccountError, reloaded.open, "dup"), "account loaded from snapshot is not re-openable")

    # snapshot taken on a closed account
    s2 = EventStore()
    c = Account("c")
    c.open("cy")
    c.deposit(5)
    c.withdraw(5)
    c.close("done")
    c.save(s2)
    c.snapshot(s2)
    lc = Account.load(s2, "c")
    check(attrs(lc) == ("c", "cy", 0, 0, False, "done", 4), f"closed account from snapshot {attrs(lc)}")
    check(raises(AccountError, lc.deposit, 1), "closed account from snapshot rejects commands")

    # --- the snapshot is trusted (not recomputed) ---------------------------
    v, state = s.latest_snapshot("acc")
    state["balance"] = 1000
    s.save_snapshot("acc", v, state)
    trusted = Account.load(s, "acc")
    check(trusted.balance == 1000 + 25 - 70,f"load must start from the snapshot state, got {trusted.balance}")
    ignored = Account.load(s, "acc", use_snapshots=False)
    check(ignored.balance == -95, f"use_snapshots=False must ignore snapshots, got {ignored.balance}")

    # --- persistence with snapshots ----------------------------------------
    p = EventStore()
    for name in ("b", "a"):
        x = Account(name)
        x.open(name.upper(), overdraft_limit=3)
        x.deposit(7)
        x.save(p)
    xa = Account.load(p, "a")
    xa.snapshot(p)
    xa.deposit(1)
    xa.save(p)
    xa.snapshot(p)
    Account.load(p, "b").snapshot(p)
    p.save_snapshot("a", 1, {"note": ["n", 1]})
    text = persistence.dumps(p)
    lines = text.splitlines()
    check(lines[0] == '{"format":2}', f"header with snapshots: {lines[0]}")
    event_lines = [ln for ln in lines[1:] if not ln.startswith('{"snapshot"')]
    snap_lines = [ln for ln in lines[1:] if ln.startswith('{"snapshot"')]
    check(len(event_lines) == 5 and lines[1:6] == event_lines, "event lines come first, unchanged")
    check(event_lines[0] == '{"data":{"overdraft_limit":3,"owner":"B"},"position":1,"stream":"b","type":"opened","version":1}',
          f"event line layout: {event_lines[0]}")
    check(snap_lines == [
        '{"snapshot":{"state":{"note":["n",1]},"stream":"a","version":1}}',
        '{"snapshot":{"state":{"balance":7,"close_reason":null,"is_open":true,"overdraft_limit":3,"owner":"A"},"stream":"a","version":2}}',
        '{"snapshot":{"state":{"balance":8,"close_reason":null,"is_open":true,"overdraft_limit":3,"owner":"A"},"stream":"a","version":3}}',
        '{"snapshot":{"state":{"balance":7,"close_reason":null,"is_open":true,"overdraft_limit":3,"owner":"B"},"stream":"b","version":2}}',
    ], f"snapshot lines: {snap_lines}")
    check(text.endswith("}\n"), "file ends with newline")
    back = persistence.loads(text)
    check(back.latest_snapshot("a") == p.latest_snapshot("a") and back.latest_snapshot("a", 1) == (1, {"note": ["n", 1]}),
          "snapshots restored by loads")
    check(persistence.dumps(back) == text, "dumps(loads(text)) == text")
    check([e.position for e in back.all()] == [1, 2, 3, 4, 5], "positions restored")
    check(attrs(Account.load(back, "a")) == attrs(Account.load(back, "a", use_snapshots=False)), "reloaded account")

    bad = text.replace('"stream":"b","version":2}}', '"stream":"b","version":3}}')
    check(raises(ValueError, persistence.loads, bad), "snapshot beyond stream must raise ValueError")
    check(raises(ValueError, persistence.loads, text.replace('{"format":2}', '{"format":3}', 1)),
          "unknown format must raise ValueError")
    check(raises(ValueError, persistence.loads, OLD_FILE.replace('"position":5', '"position":9')),
          "position check still enforced")

    import tempfile, os
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "ledger.jsonl")
        persistence.save(p, path)
        check(persistence.load(path).latest_snapshot("b") == p.latest_snapshot("b"), "save/load files")
    print(f"OK {N} checks")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc(limit=3)
        print(f"FAIL after {N} checks: exception")
        sys.exit(1)
