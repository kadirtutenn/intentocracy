import importlib.util, json, sqlite3
from pathlib import Path

spec = importlib.util.spec_from_file_location("oracle_gap", Path(__file__).parents[1] / "evals" / "oracle_gap.py")
og = importlib.util.module_from_spec(spec); spec.loader.exec_module(og)


def test_oracle_beats_static_only_when_agents_disagree(tmp_path):
    db = tmp_path / "l.db"
    c = sqlite3.connect(db)
    c.execute("CREATE TABLE runs(agent_id, accepted, started_at, ended_at, cost, failure_type, metadata, mode, task_id)")
    # A solves k0 cheaply, fails k1; B fails k0, solves k1. Each static agent: 1/2. Oracle: 2/2.
    cells = [("A", "k0", 1, 10), ("A", "k1", 0, 10), ("B", "k0", 0, 10), ("B", "k1", 1, 10)]
    for i, (a, k, acc, w) in enumerate(cells):
        c.execute("INSERT INTO runs VALUES (?,?,?,?,?,?,?,?,?)", (a, acc, f"t{i}", "e", json.dumps(
            {"wall_time_s": w, "total_tokens": 100}), None, json.dumps({"benchmark": k}), "primary", k))
    c.commit()
    first = og.load(str(db))
    agents, keys = og.block(first, 2)
    r = og.report(first, agents, keys, "wall")
    assert r["oracle"]["accepted"] == 2 and r["gap"]["acc_gap"] == 1
    assert r["random"]["accepted"] == 1.0
