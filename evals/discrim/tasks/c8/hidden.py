"""Hidden verdict for c8 (tsdb retention / percentiles / storage v2)."""
import math
import os
import random
import signal
import sys
import time
import traceback


def _timeout(signum, frame):
    print(f"FAIL: timeout after {N} checks (too slow or hanging)")
    sys.stdout.flush()
    os._exit(1)


signal.signal(signal.SIGALRM, _timeout)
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


# written by the original code
V1 = '#tsdb v1\ncpu.load,5,3.0\ncpu.load,10,0.5\ncpu.load,20,2.0\ncpu.load,31,0.1\nmem,100,1000000000.0\nmem,160,7.5\n'


def nearest_rank(values, p):
    s = sorted(values)
    return float(s[-(-p * len(s) // 100) - 1])


def main():
    from tsdb import Database, query, dumps, loads, save, load, AGGREGATORS

    # --- backward compatibility ---------------------------------------------
    db = loads(V1)
    check(db.series("cpu.load").points() == [(5, 3.0), (10, 0.5), (20, 2.0), (31, 0.1)], "v1 file loads")
    check(db.retention("mem") is None, "no retention in v1")
    text = dumps(db)
    check(text == V1.replace("#tsdb v1", "#tsdb v2"), f"v2 output without retention: {text!r}")
    check(dumps(loads(text)) == text, "canonical v2 round trip")
    check(raises(ValueError, loads, "#tsdb v3\n") and raises(ValueError, loads, "cpu,1,2\n"), "bad headers rejected")
    check(query(db, "cpu.load", 0, 100, step=10, agg="mean") == [(0, 3.0), (10, 0.5), (20, 2.0), (30, 0.1)],
          "existing query unchanged")

    # --- set_retention validation -----------------------------------------
    db = Database()
    for bad in (0, -5, 1.5, True, "10"):
        check(raises(ValueError, db.set_retention, "x", bad), f"retention {bad!r} must raise ValueError")
    check(raises(ValueError, db.set_retention, "bad name", 10), "invalid name -> ValueError")
    check(db.retention("x") is None, "default retention None")

    # --- semantics ------------------------------------------------------------
    db.set_retention("s", 10)
    check(db.retention("s") == 10, "retention set before the first write")
    for ts in range(0, 30):
        db.write("s", ts, ts)
    s = db.series("s")
    check(s.points() == [(t, float(t)) for t in range(19, 30)], f"expiry boundary ts == T-R kept: {s.points()[:2]}")
    check(len(s) == 11 and s.first() == (19, 19.0) and s.last() == (29, 29.0), "len/first/last respect retention")
    check(s.range(0, 25) == [(t, float(t)) for t in range(19, 25)], "range respects retention")
    db.write("s", 18, 99.0)
    check(len(s) == 11 and s.first() == (19, 19.0), "write older than the cutoff is ignored")
    db.write("s", 19, -1.0)
    check(s.first() == (19, -1.0) and len(s) == 11, "last write wins inside the window")
    db.write("s", 40, 1.0)
    check([t for t, _ in s.points()] == [40], f"newer write expires older points: {s.points()}")
    db.write("s", 35, 2.0)
    db.write("s", 30, 3.0)
    db.write("s", 29, 4.0)
    check([t for t, _ in s.points()] == [30, 35, 40], f"out-of-order writes inside the window kept: {s.points()}")
    db.set_retention("s", None)
    check(db.retention("s") is None and [t for t, _ in s.points()] == [30, 35, 40], "removing retention keeps expired points gone")
    db.write("s", 1, 1.0)
    check(s.first() == (1, 1.0) and len(s) == 4, "without retention old writes are stored again")
    db.set_retention("s", 5)
    check([t for t, _ in s.points()] == [35, 40], f"setting retention expires immediately: {s.points()}")
    db.set_retention("s", 1000)
    check([t for t, _ in s.points()] == [35, 40], "increasing retention does not resurrect points")
    check(query(db, "s", 0, 100) == [(35, 2.0), (40, 1.0)], "query respects retention")

    # random comparison against a straightforward model
    rng = random.Random(5)
    bad = None
    for trial in range(200):
        R = rng.randint(1, 30)
        d = Database()
        d.set_retention("r", R)
        model = {}
        for _ in range(rng.randint(1, 60)):
            ts = rng.randint(0, 120)
            v = float(rng.randint(0, 9))
            newest = max(model) if model else None
            if newest is not None and ts < newest - R:
                continue
            model[ts] = v
            newest = max(model)
            model = {t: x for t, x in model.items() if t >= newest - R}
            d.write("r", ts, v)
        want = sorted(model.items())
        got = d.series("r").points()
        if got != want or len(d.series("r")) != len(want):
            bad = (R, got, want)
            break
    check(bad is None, f"retention model mismatch: {bad}")

    # --- percentiles ---------------------------------------------------------
    check(all(k in AGGREGATORS for k in ("p50", "p90", "p99")), "percentiles registered in AGGREGATORS")
    vals = [5.0, 1.0, 9.0, 3.0, 7.0, 2.0, 8.0, 4.0, 6.0, 10.0]
    check((AGGREGATORS["p50"](vals), AGGREGATORS["p90"](vals), AGGREGATORS["p99"](vals)) == (5.0, 9.0, 10.0),
          "nearest-rank on 10 values")
    check(AGGREGATORS["p50"]([4]) == 4.0 and isinstance(AGGREGATORS["p99"]([4]), float), "single value, float result")
    rng = random.Random(11)
    ok = True
    for _ in range(300):
        vs = [rng.randint(-50, 50) for _ in range(rng.randint(1, 250))]
        for p in (50, 90, 99):
            if AGGREGATORS[f"p{p}"](list(vs)) != nearest_rank(vs, p):
                ok = False
    check(ok, "percentiles match the nearest-rank definition")
    pdb = Database()
    for ts in range(100):
        pdb.write("lat", ts, (ts * 37) % 100)
    got = query(pdb, "lat", 0, 100, step=50, agg="p90")
    check(got == [(0, nearest_rank([(t * 37) % 100 for t in range(50)], 90)),
                  (50, nearest_rank([(t * 37) % 100 for t in range(50, 100)], 90))], f"query with p90: {got}")
    check(raises(ValueError, query, pdb, "lat", 0, 10, 5, "p95"), "unknown aggregator still rejected")

    # --- storage v2 -------------------------------------------------------------
    db = Database()
    db.set_retention("zeta", 100)
    db.set_retention("alpha", 7)
    for ts in range(0, 20):
        db.write("alpha", ts, ts / 4)
    db.write("beta", 3, 1.5)
    text = dumps(db)
    lines = text.splitlines()
    check(lines[:3] == ["#tsdb v2", "#retention alpha 7", "#retention zeta 100"], f"v2 header/retention lines: {lines[:3]}")
    check(lines[3] == "alpha,12,3.0" and lines[-1] == "beta,3,1.5" and len(lines) == 3 + 8 + 1,
          f"expired points not written: {lines[3:]}")
    back = loads(text)
    check(dumps(back) == text, "canonical v2 round trip with retention")
    check(back.retention("alpha") == 7 and back.retention("zeta") == 100 and back.retention("beta") is None,
          "retentions restored")
    back.write("alpha", 30, 0.0)
    check([t for t, _ in back.series("alpha").points()] == [30], "restored retention applies to later writes")
    back.write("zeta", 1, 1.0)
    back.write("zeta", 500, 1.0)
    check(len(back.series("zeta")) == 1, "retention set before any point (restored) applies")
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "db.tsdb")
        save(db, path)
        check(dumps(load(path)) == text, "save/load")

    # --- performance -------------------------------------------------------------
    big = Database()
    big.set_retention("m", 50000)
    t0 = time.perf_counter()
    for ts in range(300000):
        big.write("m", ts, 1.0)
        if ts % 1000 == 0 and time.perf_counter() - t0 > 3.0:
            check(False, f"writes too slow: {ts} writes after {time.perf_counter() - t0:.1f}s")
    t_write = time.perf_counter() - t0
    total = 0
    for i in range(5000):
        lo = 250000 + (i * 7919) % 49900
        total += len(query(big, "m", lo, lo + 100))
    dt = time.perf_counter() - t0
    check(total == 5000 * 100, f"windowed queries returned {total} points")
    check(dt < 3.0, f"300,000 writes + 5,000 queries took {dt:.2f}s (limit 3s)")
    check(len(big.series("m")) == 50001 and big.series("m").first() == (249999, 1.0), "retained window after bulk write")
    print(f"OK {N} checks (writes {t_write:.2f}s, total {dt:.2f}s)")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc(limit=3)
        print(f"FAIL after {N} checks: exception")
        sys.exit(1)
