"""Python eşi: `run_intent` ek yükü (sahte ajan, disk DB). Çıktı: read_only_verified_ms_median / write_worktree_ms_median.
Kullanım: H=$(mktemp -d) PYTHONPATH=src:. INTENTOCRACY_HOME=$H INTENTOCRACY_EMBEDDING_BACKEND=none uv run python rust/parity/orch_bench.py"""
import json, os, statistics, subprocess, tempfile, time
from pathlib import Path

from intentocracy import db, orchestrator
from intentocracy.config import load_settings
from tests.helpers import agent, git_repo

settings = load_settings()
conn = db.connect(settings.db_path)
agent(conn, "claude:default@haiku")
proj = git_repo(Path(tempfile.mkdtemp()) / "proj")


def run(cmd, **kw):
    out = {"type": "result", "is_error": False, "result": json.dumps({"STATUS": "DONE", "RESULT": "app.py prints hi", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9}),
           "total_cost_usd": 0.01, "num_turns": 1, "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 20}, "permission_denials": []}
    return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")


def write_run(cmd, **kw):
    (Path(kw["cwd"]) / "app.py").write_text("def greet():\n    return 'hi'\n")
    return run(cmd, **kw)


def t(f):
    s = time.perf_counter(); f(); return (time.perf_counter() - s) * 1e3


from intentocracy import workspace
_g, _n, _ms = workspace._git, [0], [0.0]
def _timed(*a, **k):
    s0 = time.perf_counter(); r = _g(*a, **k); _n[0] += 1; _ms[0] += (time.perf_counter() - s0) * 1e3; return r
workspace._git = _timed
ro = [t(lambda i=i: orchestrator.run_intent(conn, settings, f"summarize part {i} of app.py", proj, run=run, verify_cmds=["test -f app.py"])) for i in range(30)]
wr = [t(lambda i=i: orchestrator.run_intent(conn, settings, f"add a greeting function {i} to app.py", proj, run=write_run, allow_write=True, verify_cmds=["grep -q greet app.py"])) for i in range(15)]
n0, m0 = _n[0], _ms[0]
print(f"read_only_verified_ms_median={statistics.median(ro):.1f} write_worktree_ms_median={statistics.median(wr):.1f}")
print(f"git_calls_total={_n[0]} git_ms_total={_ms[0]:.0f} (30 read-only + 15 write runs)")
