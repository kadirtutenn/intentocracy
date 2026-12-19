"""Hidden verdict for c4 (taskgraph levels / affected)."""
import random
import signal
import sys
import time
import traceback



def _timeout(signum, frame):
    print(f"FAIL: timeout after {N} checks (too slow or hanging)")
    sys.stdout.flush()
    import os
    os._exit(1)


signal.signal(signal.SIGALRM, _timeout)
signal.alarm(40)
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


def build(Graph, spec):
    g = Graph()
    for name, deps in spec.items():
        g.add(name, deps)
    return g


# --- brute-force references, straight from the definitions in prompt.md -----
def ref_levels(spec):
    memo = {}

    def lv(n):
        if n not in memo:
            memo[n] = 0 if not spec[n] else 1 + max(lv(d) for d in spec[n])
        return memo[n]
    out = {}
    for n in spec:
        out.setdefault(lv(n), []).append(n)
    return [sorted(out[k]) for k in range(len(out))]


def ref_affected(spec, changed):
    subset = set(changed)
    grew = True
    while grew:
        grew = False
        for n, deps in spec.items():
            if n not in subset and any(d in subset for d in deps):
                subset.add(n)
                grew = True
    out, done = [], set()
    while len(out) < len(subset):
        ready = [n for n in subset if n not in done and all(d in done or d not in subset for d in spec[n])]
        n = min(ready)
        out.append(n)
        done.add(n)
    return out


def snapshot(g):
    return [(n, tuple(g.deps(n)), tuple(g.dependents(n))) for n in g.nodes()]


def main():
    import taskgraph
    from taskgraph import Graph, topo_order, UnknownTask, CycleError, levels, affected
    from taskgraph import plan
    from taskgraph.cycles import find_cycle

    check(taskgraph.levels is levels and taskgraph.affected is affected, "exported from the package")
    check(levels(Graph()) == [] and affected(Graph(), []) == [], "empty graph")

    spec = {"app": ["lib", "assets"], "lib": ["core"], "core": [], "assets": [], "docs": [],
            "test": ["app", "core"], "bench": ["lib"]}
    g = build(Graph, spec)
    before = snapshot(g)
    check(levels(g) == [["assets", "core", "docs"], ["lib"], ["app", "bench"], ["test"]], f"levels {levels(g)}")
    check(affected(g, ["core"]) == ["core", "lib", "app", "bench", "test"], f"affected core {affected(g, ['core'])}")
    check(affected(g, ["assets", "assets"]) == ["assets", "app", "test"], "duplicates in changed")
    check(affected(g, iter(["docs"])) == ["docs"], "iterable changed / no dependents")
    check(affected(g, []) == [], "empty changed")
    check(raises(UnknownTask, affected, g, ["nope"]), "unknown changed name -> UnknownTask")
    check(plan.render_levels(g) == "level 0: assets, core, docs\nlevel 1: lib\nlevel 2: app, bench\nlevel 3: test",
          f"render_levels: {plan.render_levels(g)!r}")
    check(snapshot(g) == before, "levels/affected must not modify the graph")
    check(plan.render(g).splitlines()[0] == "1. assets" and topo_order(g)[-1] == "test", "existing plan/topo unchanged")

    # subgraph ordering: dependencies outside the affected set are ignored
    g2 = build(Graph, {"b": ["z", "c"], "c": [], "y": [], "z": [], "a": []})
    check(affected(g2, ["c", "y"]) == ["c", "b", "y"], f"subgraph order {affected(g2, ['c', 'y'])}")
    g3 = build(Graph, {"m": ["x"], "x": [], "k": ["q"], "q": [], "n": ["m", "k"]})
    check(affected(g3, ["x", "q"]) == ["q", "k", "x", "m", "n"], f"subgraph order 2 {affected(g3, ['x', 'q'])}")

    # error contract
    gu = build(Graph, {"a": ["b"], "b": ["ghost"], "c": []})
    check(raises(UnknownTask, levels, gu), "levels: missing dependency -> UnknownTask")
    check(raises(UnknownTask, affected, gu, ["c"]), "affected: missing dependency -> UnknownTask")
    gc = build(Graph, {"a": [], "x": ["a", "z"], "y": ["x"], "z": ["y"], "w": ["a"]})
    try:
        topo_order(gc)
        expected = None
    except CycleError as exc:
        expected = exc.path
    check(expected == ["x", "z", "y", "x"], f"sanity: topo_order cycle {expected}")
    for fn, args in ((levels, ()), (affected, (["a"],)), (affected, (["w"],))):
        try:
            fn(gc, *args)
            got = None
        except CycleError as exc:
            got = exc.path
        except Exception as exc:
            got = repr(exc)
        check(got == expected, f"{fn.__name__}{args}: cycle path {got} != {expected}")

    # randomized comparison against the definitions
    rng = random.Random(1234)
    letters = "abcdefghijklmnop"
    bad = None
    for trial in range(300):
        size = rng.randint(1, 12)
        names = rng.sample(letters, size)
        sp = {}
        for i, nm in enumerate(names):
            k = rng.randint(0, min(i, 3))
            sp[nm] = rng.sample(names[:i], k)
        order = list(sp.items())
        rng.shuffle(order)
        gr = build(Graph, dict(order))
        if levels(gr) != ref_levels(sp):
            bad = ("levels", sp, levels(gr), ref_levels(sp))
            break
        ch = rng.sample(names, rng.randint(1, min(3, size)))
        if affected(gr, ch) != ref_affected(sp, ch):
            bad = ("affected", sp, ch, affected(gr, ch), ref_affected(sp, ch))
            break
    check(bad is None, f"random graph mismatch: {bad}")

    # performance contract
    r = random.Random(7)
    big = Graph()
    n = 50000
    for i in range(n):
        d = set() if i == 0 else {i - 1}
        if i > 1:
            lo = max(0, i - 1000)
            d.add(r.randrange(lo, i))
            d.add(r.randrange(lo, i))
        big.add(f"t{i:06d}", [f"t{j:06d}" for j in sorted(d)])
    check(big.edge_count() > 145000, "sanity: perf graph size")
    t0 = time.perf_counter()
    lv = levels(big)
    t_levels = time.perf_counter() - t0
    check(t_levels < 2.0, f"levels took {t_levels:.2f}s on 50k tasks (limit 2s)")
    check(len(lv) == n and lv[0] == ["t000000"] and lv[-1] == [f"t{n - 1:06d}"], "levels on chain graph")
    t0 = time.perf_counter()
    af = affected(big, ["t000000"])
    t_aff = time.perf_counter() - t0
    check(t_aff < 2.0, f"affected took {t_aff:.2f}s on 50k tasks (limit 2s)")
    check(len(af) == n and af[0] == "t000000" and af[-1] == f"t{n - 1:06d}", "affected on chain graph")
    t0 = time.perf_counter()
    af2 = affected(big, [f"t{n - 5:06d}"])
    check(af2 == [f"t{i:06d}" for i in range(n - 5, n)], f"affected near the end {af2}")
    check(time.perf_counter() - t0 < 2.0, "affected with a small result is fast")
    print(f"OK {N} checks (levels {t_levels:.2f}s, affected {t_aff:.2f}s)")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc(limit=3)
        print(f"FAIL after {N} checks: exception")
        sys.exit(1)
