"""Runnable self-check on a tiny synthetic block: `uv run python evals/replay/selfcheck.py`. Touches no ledger."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import policies as pol   # noqa: E402


def run(agent, tier, key, ok, cost, t):
    return {"agent": agent, "tier": tier, "key": key, "accepted": ok, "started": f"t{t:02d}", "ended": f"t{t:02d}z",
            "cost": {"tok": cost}}


def demo():
    # cheap (tier 1, cost 1) fails key B; strong (tier 2, cost 10) always passes
    blk = {"A": {"cheap": run("cheap", 1, "A", True, 1, 10), "strong": run("strong", 2, "A", True, 10, 11)},
           "B": {"cheap": run("cheap", 1, "B", False, 1, 20), "strong": run("strong", 2, "B", True, 10, 21)},
           "C": {"cheap": run("cheap", 1, "C", True, 1, 30), "strong": run("strong", 2, "C", True, 10, 31)}}
    evid = sorted((r for v in blk.values() for r in v.values()), key=lambda r: r["started"])

    # cascade ADDS the failed attempt's cost: 1 + (1 + 10) + 1 = 13 over 3 accepted keys
    cas = pol.replay(blk, evid, "tok", "cascade")
    assert [r["cost"] for r in cas] == [1, 11, 1] and [r["attempts"] for r in cas] == [1, 2, 1]
    assert pol.cpa(cas)["cpa"] == 13 / 3

    # CPA is a ratio of aggregates: fixed cheap pays 3 for 2 accepted = 1.5 (the mean of per-key ratios is undefined on B)
    fx = pol.replay(blk, evid, "tok", "fixed:cheap", fn=pol.fixed("cheap"))
    assert pol.cpa(fx)["cpa"] == 3 / 2 and pol.cpa(fx)["accepted"] == 2

    # oracle: cheapest accepted per key = 1 + 10 + 1
    assert pol.cpa(pol.replay(blk, evid, "tok", "oracle"))["cpa"] == 12 / 3

    # no look-ahead: at key A nothing has ended; at key C only runs that ended before C's first run count
    p, n, c = pol.estimates(evid, ["cheap", "strong"], pol.first_runs(blk)["A"], "tok")
    assert n == {"cheap": 0, "strong": 0} and c == {"cheap": None, "strong": None} and p["cheap"] == 0.5
    p, n, c = pol.estimates(evid, ["cheap", "strong"], pol.first_runs(blk)["C"], "tok")
    assert n == {"cheap": 2, "strong": 2} and p["cheap"] == 2 / 4 and p["strong"] == 3 / 4 and c["cheap"] == 1
    # a poisoned FUTURE run must not move any decision on the existing keys
    poisoned = evid + [run("cheap", 1, "Z", False, 10 ** 9, 99)]
    assert pol.replay(blk, poisoned, "tok", "p_over_c") == pol.replay(blk, evid, "tok", "p_over_c")

    # unknown cost stays unknown: never zero, CPA is withheld and the attempt is counted
    blk["C"]["cheap"]["cost"]["tok"] = None
    m = pol.cpa(pol.replay(blk, evid, "tok", "fixed:cheap", fn=pol.fixed("cheap")))
    assert m["cpa"] is None and m["unknown_cost_attempts"] == 1
    assert pol.paired_bootstrap(pol.replay(blk, evid, "tok", "cascade"), cas)["ci95"] is None

    # paired bootstrap: a policy against itself differs by exactly 0; seeded, so reproducible
    b = pol.paired_bootstrap(cas, cas)
    assert b["diff"] == 0 and b["ci95"] == [0, 0]
    d1, d2 = pol.paired_bootstrap(cas, fx), pol.paired_bootstrap(cas, fx)
    assert d1 == d2 and d1["skipped"] > 0   # replicates with no accepted key are skipped and counted, not zero-filled

    # lambda rule = intentocracy.imara.rule: a flaky cheap agent wins while lambda is small, loses once it is large
    att = lambda a, ok, c: {"agent_id": a, "accepted": ok, "tok": c}
    atts = [att("cheap", ok, 1) for ok in (True, False, False)] + [att("strong", True, 10)] * 3
    p_hat = {"cheap": 1 / 3, "strong": 1.0}
    assert pol.imara.lam(atts, "tok") == 33 / 4 and pol.imara.rule(p_hat, atts, "tok", None)["pick"] == "cheap"
    atts += [att("dud", False, 100)] * 3
    assert pol.imara.rule(p_hat, atts, "tok", None)["pick"] == "strong"
    # fewer than MIN_N costed attempts per agent before every key here: nothing is ranked, the replay falls back
    assert pol.replay(blk, evid, "tok", "lambda_rule") == pol.replay(blk, evid, "tok", "cheapest")
    print("selfcheck ok")


if __name__ == "__main__":
    demo()
