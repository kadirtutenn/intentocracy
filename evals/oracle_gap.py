"""Routing headroom on a ledger copy: random vs best static agent vs per-key oracle, on a COMPLETE block (every agent
in the block ran every key), so no outcome is imputed. Same row filter as economics.baseline_report; first run per
(agent, key). Cost units: wall seconds (comparable across runtimes) and tokens incl. cache reads (agy's reported total
excludes them, so they are added back; still indicative only). Usage: python -I evals/oracle_gap.py <db copy> [min_keys]"""
import json, sqlite3, sys

def load(path):
    c = sqlite3.connect(path)   # run on a copy, never the live ledger
    rows = c.execute("""SELECT r.agent_id, r.accepted, r.started_at, r.cost, r.failure_type,
                coalesce(json_extract(r.metadata,'$.benchmark'), r.task_id) AS k
            FROM runs r WHERE r.mode IN ('primary','replay','shadow') AND r.ended_at IS NOT NULL AND r.accepted IS NOT NULL
              AND coalesce(json_extract(r.metadata,'$.role'),'') != 'planner' AND r.agent_id NOT LIKE '%:plan@%'
            ORDER BY r.started_at""").fetchall()
    first = {}
    for a, acc, _, cost, ft, k in rows:
        if ft == "ENVIRONMENT" or (a, k) in first:
            continue
        c_ = json.loads(cost or "{}")
        tok = c_.get("total_tokens")
        if tok is not None and a.startswith("agy:"):
            tok += c_.get("cache_read_tokens") or 0
        first[(a, k)] = (bool(acc), c_.get("wall_time_s"), tok)
    return first

def block(first, min_keys):
    """Greedy: start from all agents with >= min_keys keys, drop the one whose removal grows the common key set most."""
    keys_of = {}
    for a, k in first:
        keys_of.setdefault(a, set()).add(k)
    agents = [a for a, ks in keys_of.items() if len(ks) >= min_keys]
    common = lambda ag: set.intersection(*(keys_of[a] for a in ag)) if ag else set()
    while len(agents) > 2 and len(common(agents)) < min_keys:
        agents.remove(max(agents, key=lambda a: len(common([b for b in agents if b != a]))))
    return sorted(agents), sorted(common(agents))

def policy(picks):
    """picks: list of (accepted, wall, tok). Cost per accepted counts failed attempts' cost too."""
    acc = sum(p[0] for p in picks)
    per = lambda i: round(sum(p[i] for p in picks) / acc, 1) if acc and all(p[i] is not None for p in picks) else None
    return {"accepted": acc, "keys": len(picks), "wall_s_per_acc": per(1), "tok_per_acc": per(2)}

def report(first, agents, keys, unit):
    i = {"wall": 1, "tok": 2}[unit]
    cell = lambda a, k: first[(a, k)]
    static = {a: policy([cell(a, k) for k in keys]) for a in agents}
    # oracle: cheapest accepted run per key, else the cheapest failure (the oracle still pays for one attempt)
    def best(k):
        runs = [cell(a, k) for a in agents]
        ok = [r for r in runs if r[0] and r[i] is not None]
        return min(ok or runs, key=lambda r: (r[i] is None, r[i] or 0))
    oracle = policy([best(k) for k in keys])
    # random: expectation over agents, per key
    exp_acc = sum(sum(cell(a, k)[0] for a in agents) / len(agents) for k in keys)
    exp_cost = sum(sum(cell(a, k)[i] or 0 for a in agents) / len(agents) for k in keys)
    rand = {"accepted": round(exp_acc, 1), "keys": len(keys), f"{unit}_per_acc": round(exp_cost / exp_acc, 1)}
    key = f"{'wall_s' if unit == 'wall' else 'tok'}_per_acc"
    best_static = min((a for a in agents if static[a][key] is not None),
                      key=lambda a: (-static[a]["accepted"], static[a][key]))
    s, o = static[best_static], oracle
    gap = {"acc_gap": o["accepted"] - s["accepted"],
           "cost_ratio_static_over_oracle": round(s[key] / o[key], 2) if s[key] and o[key] else None}
    return {"unit": unit, "random": rand, "static": static, "best_static": best_static, "oracle": oracle, "gap": gap}

if __name__ == "__main__":
    first = load(sys.argv[1])
    agents, keys = block(first, int(sys.argv[2]) if len(sys.argv) > 2 else 20)
    print(json.dumps({"agents": agents, "n_keys": len(keys),
                      "by_wall": report(first, agents, keys, "wall"),
                      "by_tokens": report(first, agents, keys, "tok")}, indent=1))
