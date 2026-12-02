"""Serve the Python daemon on INTENTOCRACY_PORT with a canned agent runner (no real runtimes), for the Rust parity probe and
latency benchmark. Usage (env): INTENTOCRACY_HOME, INTENTOCRACY_PORT; run from the repo root with PYTHONPATH=src:."""
import json, subprocess, time

from intentocracy import breakers
from intentocracy.config import load_settings
from intentocracy.daemon import ControlPlane, serve

breakers.backpressure = lambda: None


def run(cmd, **kw):
    out = {"type": "result", "is_error": False, "total_cost_usd": 0.01, "num_turns": 1, "permission_denials": [],
           "result": json.dumps({"STATUS": "DONE", "RESULT": "ok", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9}),
           "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 20}}
    return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")


s = load_settings()
serve(s, ControlPlane(s, run=run), block=False)
while True:
    time.sleep(3600)
