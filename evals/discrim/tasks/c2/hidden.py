"""Hidden verdict for c2 (notebook format v3)."""
import copy
import os
import signal
import sys
import tempfile
import time
import traceback

os.environ["TZ"] = "America/New_York"   # requirements say UTC regardless of local zone
time.tzset()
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


# written by the original code (format versions 1 and 2)
V1 = 'NBK/1 75d30a64\n{"name":"Café log","notes":[["a","Alpha","first line",1700000000],["b","Beta","",0],["c","Gamma ☕","x",1709251199]]}'
V2 = 'NBK/2 3f0f0e42\n{"name":"home","notes":[{"body":"body","created":1704067200,"id":"z","pinned":true,"title":"Zed"},{"body":"","created":1,"id":"m","pinned":false,"title":"Mid"}]}'
V2_MD = '# home\n\n## Zed (pinned)\n_2024-01-01_\n\nbody\n\n## Mid\n_1970-01-01_\n'


def main():
    import json
    from notebook import (Note, Notebook, dumps, loads, save, load, CURRENT_VERSION,
                          CorruptFile, UnsupportedVersion)
    from notebook import format as fmt, migrations, search, export

    check(CURRENT_VERSION == 3 and fmt.CURRENT_VERSION == 3, "CURRENT_VERSION must be 3")

    # --- Note construction ------------------------------------------------
    n = Note("a", "T", created=1700000000)
    check(n.created_at == "2023-11-14T22:13:20Z", f"created -> UTC created_at, got {n.created_at!r}")
    check(n.created == 1700000000 and type(n.created) is int, "created property returns int epoch")
    n2 = Note("a", "T", "", False, 1700000000)
    check(n2 == n, "positional created still accepted")
    n3 = Note("a", "T", created_at="2023-11-14T22:13:20Z")
    check(n3 == n and n3.created == 1700000000, f"created_at -> created, got {n3.created}")
    check(Note("d", "D").created_at == "1970-01-01T00:00:00Z" and Note("d", "D").created == 0, "default time")
    check(raises(ValueError, Note, "a", "T", created=5, created_at="2023-11-14T22:13:20Z"), "both -> ValueError")
    for bad in ("2023-11-14 22:13:20Z", "2023-11-14T22:13:20", "2023-11-14T22:13:20+00:00",
                "2023-13-14T22:13:20Z", "2023-11-14T22:13:20.5Z"):
        check(raises(ValueError, Note, "a", "T", created_at=bad), f"bad created_at {bad!r} must raise ValueError")
    check(raises(ValueError, Note, "a", "T", created=-1), "negative created still rejected")
    check(raises(AttributeError, setattr, n, "created", 5), "created must be read-only")
    t = Note("t", "T", tags=["  Work", "home", "WORK", "alpha "])
    check(t.tags == ("alpha", "home", "work"), f"tag normalisation, got {t.tags!r}")
    check(Note("t", "T").tags == (), "default tags ()")
    check(Note("t", "T", tags=(x for x in ["b", "A"])).tags == ("a", "b"), "tags from a generator")
    check(raises(ValueError, Note, "t", "T", tags=["ok", "   "]), "blank tag -> ValueError")
    check(raises(TypeError, Note, "t", "T", tags="work"), "a single string -> TypeError")
    check(Note("t", "T", tags=["a"]) != Note("t", "T", tags=["b"]), "tags take part in equality")
    check(Note("t", "T", created=1) != Note("t", "T", created=2), "created_at takes part in equality")

    # --- v3 payload and canonical round trip --------------------------------
    nb = Notebook("mix", [Note("b", "Bee", "x", True, created_at="2024-02-29T23:59:59Z", tags=["Z", "a"]),
                          Note("a", "Ay", created=86399)])
    text = dumps(nb)
    check(text.startswith("NBK/3 "), "dumps writes version 3")
    version, payload = fmt.decode(text)
    check(version == 3, "decoded version 3")
    check(payload["notes"][0] == {"id": "b", "title": "Bee", "body": "x", "pinned": True,
                                  "created_at": "2024-02-29T23:59:59Z", "tags": ["a", "z"]},
          f"v3 note payload {payload['notes'][0]}")
    check(set(payload["notes"][1]) == {"id", "title", "body", "pinned", "created_at", "tags"}, "exact v3 keys")
    check(loads(text) == nb, "v3 round trip")
    check(dumps(loads(text)) == text, "canonical v3 round trip")
    check(text == fmt.encode(payload, 3), "dumps output is canonical (encode)")

    # --- old versions -------------------------------------------------------
    nb1 = loads(V1)
    check([x.created_at for x in nb1.notes] == ["2023-11-14T22:13:20Z", "1970-01-01T00:00:00Z", "2024-02-29T23:59:59Z"],
          f"v1 timestamps {[x.created_at for x in nb1.notes]}")
    check(all(x.tags == () and x.pinned is False for x in nb1.notes), "v1 notes: no tags, not pinned")
    check(nb1.name == "Café log" and nb1.get("c").title == "Gamma ☕", "v1 text preserved")
    nb2 = loads(V2)
    check(nb2.get("z").created_at == "2024-01-01T00:00:00Z" and nb2.get("z").pinned is True, "v2 note z")
    check(nb2.get("m").created == 1, "v2 note m")
    check(dumps(nb2).startswith("NBK/3 ") and loads(dumps(nb2)) == nb2, "v2 upgraded and rewritten as v3")
    check(raises(CorruptFile, loads, V2.replace("Zed", "Zee")), "checksum still verified")
    check(raises(CorruptFile, loads, "XXX/2" + V2[5:]), "magic still verified")
    v4 = fmt.encode({"name": "n", "notes": []}, 4)
    check(raises(UnsupportedVersion, loads, v4), "version 4 unsupported")

    # --- migration rules ----------------------------------------------------
    p1 = json.loads(V1.split("\n", 1)[1])
    p2 = json.loads(V2.split("\n", 1)[1])
    keep1, keep2 = copy.deepcopy(p1), copy.deepcopy(p2)
    up1 = migrations.upgrade(p1, 1)
    up2 = migrations.upgrade(p2, 2)
    check(p1 == keep1 and p2 == keep2, "migrations must not mutate their argument")
    check(sorted(migrations.MIGRATIONS) == [1, 2], f"MIGRATIONS keys {sorted(migrations.MIGRATIONS)}")
    check(migrations.MIGRATIONS[1](keep1)["notes"][0] == {"id": "a", "title": "Alpha", "body": "first line",
                                                          "pinned": False, "created": 1700000000},
          "MIGRATIONS[1] still converts 1 -> 2 only")
    step = migrations.MIGRATIONS[2](keep2)
    check(keep2 == json.loads(V2.split("\n", 1)[1]), "MIGRATIONS[2] is pure")
    check(step["notes"][0] == {"id": "z", "title": "Zed", "body": "body", "pinned": True,
                               "created_at": "2024-01-01T00:00:00Z", "tags": []}, f"2 -> 3 note {step['notes'][0]}")
    check(up1["notes"][2]["created_at"] == "2024-02-29T23:59:59Z" and up2 == step, "upgrade chains to v3")

    # --- files.load backups --------------------------------------------------
    with tempfile.TemporaryDirectory() as d:
        for name, text_old, ver in (("one.nbk", V1, 1), ("two.nbk", V2, 2)):
            path = os.path.join(d, name)
            with open(path, "w", encoding="utf-8", newline="") as fh:
                fh.write(text_old)
            loaded = load(path)
            with open(f"{path}.v{ver}.bak", encoding="utf-8", newline="") as fh:
                check(fh.read() == text_old, f"backup of v{ver} must be the original payload re-encoded")
            save(loaded, path)
            check(load(path) == loaded, f"save/load of upgraded v{ver}")

    # --- existing callers ---------------------------------------------------
    check(export.to_markdown(nb2) == V2_MD, "export.to_markdown unchanged")
    check([x.id for x in search.recent(nb1, 0)] == ["c", "a", "b"], "search.recent unchanged")
    check([x.id for x in search.recent(nb1, 1700000000)] == ["c", "a"], "search.recent since")
    check([x.id for x in search.find(nb1, "ALPHA")] == ["a"] and [x.id for x in search.pinned(nb2)] == ["z"],
          "search.find / pinned unchanged")

    # --- search.tagged ------------------------------------------------------
    tb = Notebook("t", [Note("3", "c", tags=["Work"]), Note("1", "a", tags=["work", "x"]), Note("2", "b")])
    check([x.id for x in search.tagged(tb, "  WORK ")] == ["1", "3"], "search.tagged normalises and sorts")
    check(search.tagged(tb, "none") == [], "search.tagged no hits")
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
