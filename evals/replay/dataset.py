"""Read-only loader for the historical ledger: plain rows, the full-information block, the logged primary decisions.
Never writes to the ledger, never reads task/intent text (ids, verdicts and cost components only)."""
import json, os, sqlite3, sys
from pathlib import Path

from intentocracy.economics import EXCLUDED_FAILURES, _attempt_cost
from intentocracy.imara import usd   # list-price USD from the packaged src/intentocracy/prices.json: one table
from intentocracy.router import COST_WEIGHTS

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from oracle_gap import block as _greedy_block   # noqa: E402  (complete-block selection, reused not copied)

DB = os.environ.get("INTENTOCRACY_REPLAY_DB", os.path.expanduser("~/hilren-livetest-backup/dot-intentocracy/intentocracy.db"))
UNITS = ("tok", "usd", "wall")   # router-weighted tokens | list-price USD | wall seconds; None = unknown, never zero


def connect(path: str = DB) -> sqlite3.Connection:
    c = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    c.row_factory = sqlite3.Row
    return c


def load(path: str = DB) -> list[dict]:
    """Every run with a verdict, in start order. ENVIRONMENT failures and planner runs are flagged, not dropped."""
    c = connect(path)
    out = []
    for r in c.execute("""SELECT r.run_id, r.task_id, r.agent_id, r.mode, r.accepted, r.failure_type, r.started_at, r.ended_at,
                                 r.cost, json_extract(r.metadata,'$.benchmark') AS key, json_extract(r.metadata,'$.role') AS role,
                                 json_extract(a.metadata,'$.tier') AS tier, t.bucket
                          FROM runs r LEFT JOIN agents a ON a.agent_id=r.agent_id LEFT JOIN tasks t ON t.task_id=r.task_id
                          WHERE r.ended_at IS NOT NULL AND r.accepted IS NOT NULL ORDER BY r.started_at, r.run_id"""):
        cost = json.loads(r["cost"] or "{}")
        a = r["agent_id"]
        out.append({"run_id": r["run_id"], "task_id": r["task_id"], "agent": a, "tier": r["tier"], "mode": r["mode"],
                    "accepted": bool(r["accepted"]), "failure": r["failure_type"], "started": r["started_at"],
                    "ended": r["ended_at"], "key": r["key"], "bucket": r["bucket"],
                    "env": r["failure_type"] in EXCLUDED_FAILURES, "planner": r["role"] == "planner" or ":plan@" in a,
                    "cost": {"tok": _attempt_cost(cost, a.split(":")[0], COST_WEIGHTS), "usd": usd(cost, a),
                             "wall": cost.get("wall_time_s")},
                    "cli_usd": cost.get("monetary_estimated_usd")})
    c.close()
    return out


def evidence(rows: list[dict]) -> list[dict]:
    """Rows that count for an agent's economics: executor runs with a verdict, ENVIRONMENT excluded."""
    return [r for r in rows if not r["env"] and not r["planner"] and r["mode"] in ("primary", "replay", "shadow")]


def full_information_block(rows: list[dict], min_agents: int = 2) -> dict[str, dict[str, dict]]:
    """{benchmark key: {agent: first run}} for keys that >= min_agents agents ran with a verdict. Nothing is imputed:
    an agent absent from a key simply is not eligible there."""
    first: dict[str, dict[str, dict]] = {}
    for r in evidence(rows):
        if r["key"]:
            first.setdefault(r["key"], {}).setdefault(r["agent"], r)
    return {k: v for k, v in first.items() if len(v) >= min_agents}


def complete_block(blk: dict[str, dict[str, dict]], min_keys: int = 20) -> dict[str, dict[str, dict]]:
    """The sub-block where EVERY kept agent ran EVERY kept key (greedy, evals/oracle_gap.block): a fixed agent is defined."""
    agents, keys = _greedy_block({(a, k): 1 for k, v in blk.items() for a in v}, min_keys)
    return {k: {a: blk[k][a] for a in agents} for k in keys}


def primary_decisions(path: str = DB) -> list[dict]:
    """Logged routing decisions joined to their primary run. Descriptive only: the logging policy chose one agent per
    task, so nothing here says what another agent would have done."""
    c = connect(path)
    out = [dict(r) for r in c.execute(
        """SELECT d.routing_id, d.task_id, d.selected_agent_id AS agent, d.policy_version, d.exploration, d.created_at,
                  json_array_length(d.candidates) AS n_candidates, r.accepted, r.failure_type AS failure
           FROM routing_decisions d LEFT JOIN runs r
             ON r.mode='primary' AND json_extract(r.metadata,'$.routing_id')=d.routing_id ORDER BY d.created_at""")]
    c.close()
    return out


if __name__ == "__main__":
    rows = load()
    blk = full_information_block(rows)
    cb = complete_block(blk)
    unknown = {u: sum(1 for v in blk.values() for r in v.values() if r["cost"][u] is None) for u in UNITS}
    print(json.dumps({"runs_with_verdict": len(rows), "block_keys": len(blk), "block_cells": sum(len(v) for v in blk.values()),
                      "agents_per_key": sorted({len(v) for v in blk.values()}), "unknown_cost_cells": unknown,
                      "complete_block": {"keys": len(cb), "agents": sorted(next(iter(cb.values())))},
                      "primary_decisions": len(primary_decisions())}, indent=1))
