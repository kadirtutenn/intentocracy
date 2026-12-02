import json
import subprocess
from pathlib import Path

import pytest

from intentocracy import adapters
from intentocracy.mandate import parse_worker_return

FIX = Path(__file__).parent / "fixtures"
AGENTS = {
    "claude": {"agent_id": "claude:default@haiku", "adapter": "claude", "model": "haiku", "metadata": {"role": "default"}},
    "codex": {"agent_id": "codex:default@gpt-5.6-luna", "adapter": "codex", "model": "gpt-5.6-luna", "metadata": {"role": "default"}},
    "opencode": {"agent_id": "opencode:plan@opencode/big-pickle", "adapter": "opencode", "model": "opencode/big-pickle",
                 "metadata": {"role": "plan"}},
    "agy": {"agent_id": "agy:default@default", "adapter": "agy", "model": "default", "metadata": {"role": "default"}},
}


def test_claude_command_modes():
    a = adapters.ADAPTERS["claude"]
    read = a.command(AGENTS["claude"], "p", Path("."), False, None, 60)
    write = a.command(AGENTS["claude"], "p", Path("."), True, None, 60)
    assert read[read.index("--permission-mode") + 1] == "plan" and "--safe-mode" in read
    assert write[write.index("--permission-mode") + 1] == "acceptEdits"


def test_codex_command_sandbox():
    cmd = adapters.ADAPTERS["codex"].command(AGENTS["codex"], "p", Path("/w"), False, Path("/o"), 60)
    assert cmd[cmd.index("-s") + 1] == "read-only" and cmd[cmd.index("-C") + 1] == "/w" and cmd[-1] == "p"


def test_agy_write_only_with_skip_permissions():
    a = adapters.ADAPTERS["agy"]
    assert "--dangerously-skip-permissions" not in a.command(AGENTS["agy"], "p", Path("."), False, None, 60)
    assert "--dangerously-skip-permissions" in a.command(AGENTS["agy"], "p", Path("."), True, None, 60)


@pytest.mark.parametrize("cli", ["claude", "codex", "opencode", "agy"])
def test_parse_real_fixture(cli, tmp_path):
    final, usage, err = adapters.ADAPTERS[cli].extract((FIX / f"{cli}.out").read_text(), tmp_path / "none")
    assert err is None or cli == "agy"   # the agy fixture is an empty reply with a denied tool: an error by design, tokens still count
    assert parse_worker_return(final)["RESULT"] == "probe ok"
    assert usage["telemetry"] == adapters.TELEMETRY and usage["total_tokens"] > 0


# Exact meanings, measured from real output of a reasoning-heavy prompt (fixtures/*_reasoning.out).
# fresh = uncached input; output INCLUDES reasoning; unreported fields are None, never 0.
EXPECTED = {
    "claude": dict(input_fresh_tokens=2, cache_read_tokens=8368, cache_write_tokens=6728, output_tokens=189,
                   reasoning_tokens=163, total_tokens=15287),          # thinking is a subset of output_tokens
    "codex": dict(input_fresh_tokens=10415, cache_read_tokens=8960, cache_write_tokens=None, output_tokens=78,
                  reasoning_tokens=61, total_tokens=19453),           # input_tokens includes cached; reasoning ⊂ output
    "opencode": dict(input_fresh_tokens=15071, cache_read_tokens=98, cache_write_tokens=0, output_tokens=455,
                     reasoning_tokens=434, total_tokens=15624),       # reasoning reported OUTSIDE output: added once
    "agy": dict(input_fresh_tokens=18608, cache_read_tokens=0, cache_write_tokens=None, output_tokens=1071,
                reasoning_tokens=921, total_tokens=19679),            # total = input + output; thinking ⊂ output
}


@pytest.mark.parametrize("cli", list(EXPECTED))
def test_token_semantics_regression(cli, tmp_path):
    _, usage, err = adapters.ADAPTERS[cli].extract((FIX / f"{cli}_reasoning.out").read_text(), tmp_path / "none")
    assert err is None or cli == "agy"   # the agy fixture is an empty reply with a denied tool: an error by design
    assert {k: usage[k] for k in EXPECTED[cli]} == EXPECTED[cli]
    assert usage["reasoning_tokens"] <= usage["output_tokens"]
    assert usage["prefill_tokens"] is None  # no runtime reports prefill: unknown, not zero


def test_codex_reasoning_not_double_counted(tmp_path):
    _, usage, _ = adapters.ADAPTERS["codex"].extract((FIX / "codex_reasoning.out").read_text(), tmp_path / "none")
    assert usage["output_tokens"] == 78  # not 78 + 61


def test_agy_input_excludes_cache_reads(tmp_path):
    out = json.dumps({"status": "SUCCESS", "response": "x", "usage": {"input_tokens": 100, "output_tokens": 5,
                                                                         "cache_read_tokens": 40, "total_tokens": 105}})
    _, usage, _ = adapters.ADAPTERS["agy"].extract(out, tmp_path / "none")
    assert usage["input_fresh_tokens"] == 100 and usage["cache_read_tokens"] == 40  # measured: cache_read > input in 186/191 runs
    assert usage["total_tokens"] == 105 and "turns" not in usage and usage["conversation_turns"] is None


@pytest.mark.parametrize("cli,needle", [("codex", "not supported"), ("opencode", "subscription")])
def test_parse_real_error_fixture(cli, needle, tmp_path):
    final, usage, err = adapters.ADAPTERS[cli].extract((FIX / f"{cli}_error.out").read_text(), tmp_path / "none")
    assert final is None and needle in err


def test_timeout_kills(tmp_path):
    def slow(cmd, **kw):
        raise subprocess.TimeoutExpired(cmd, kw["timeout"])
    r = adapters.execute(AGENTS["claude"], "p", tmp_path, write=False, timeout_s=1, run=slow)
    assert r.timed_out and r.exit_code is None and "timed out" in r.error


def test_missing_binary(tmp_path):
    def missing(cmd, **kw):
        raise FileNotFoundError(cmd[0])
    r = adapters.execute(AGENTS["agy"], "p", tmp_path, write=False, timeout_s=5, run=missing)
    assert r.error.startswith("missing binary")


def test_execute_closes_stdin_and_uses_workdir(tmp_path):
    seen = {}
    def fake(cmd, **kw):
        seen.update(kw)
        return subprocess.CompletedProcess(cmd, 0, (FIX / "claude.out").read_text(), "")
    r = adapters.execute(AGENTS["claude"], "p", tmp_path, write=False, timeout_s=5, run=fake)
    assert seen["stdin"] is subprocess.DEVNULL and seen["cwd"] == str(tmp_path) and r.error is None


@pytest.mark.live
@pytest.mark.parametrize("cli", ["claude", "codex", "opencode", "agy"])
def test_adapter_roundtrip_real(cli, tmp_path):
    prompt = 'Reply with only this JSON object: {"STATUS": "DONE", "RESULT": "probe ok"}'
    r = adapters.execute(AGENTS[cli], prompt, tmp_path, write=False, timeout_s=240)
    assert r.error is None, r.error
    assert parse_worker_return(r.final_text)["STATUS"] == "DONE"


def test_effort_flag_reaches_the_runtimes_that_support_it(tmp_path):
    from intentocracy.adapters import ADAPTERS
    claude = ADAPTERS["claude"].command({"model": "sonnet"}, "p", tmp_path, False, tmp_path / "o", 60, "high")
    assert claude[claude.index("--effort") + 1] == "high"
    codex = ADAPTERS["codex"].command({"model": "m"}, "p", tmp_path, False, tmp_path / "o", 60, "low")
    assert 'model_reasoning_effort="low"' in codex
    for name, agent in (("claude", {"model": "m"}), ("codex", {"model": "m"})):
        cmd = ADAPTERS[name].command(agent, "p", tmp_path, False, tmp_path / "o", 60)
        assert "--effort" not in cmd and not any("reasoning_effort" in c for c in cmd)   # default = runtime default
    ADAPTERS["opencode"].command({"model": "m", "metadata": {"role": "build"}}, "p", tmp_path, False, tmp_path / "o", 60, "high")
    ADAPTERS["agy"].command({"model": "default"}, "p", tmp_path, False, tmp_path / "o", 60, "high")


def test_agy_error_text_reaches_attribution():
    from intentocracy import verify
    from intentocracy.adapters import Agy
    out = '{"status":"ERROR","response":"","error":"Individual quota reached. Resets in 4h","usage":{"total_tokens":0}}'
    final, usage, err = Agy().extract(out, None)
    assert "quota" in err and any(k in err.lower() for k in verify.PROVIDER_ERRORS)


def _oc_steps(*steps):
    ev = [{"type": "step_finish", "part": {"tokens": {"total": i + r + o, "input": i, "output": o, "reasoning": 0, "cache": {"write": 0, "read": r}}}}
          for i, r, o in steps]
    return "\n".join(json.dumps(e) for e in [*ev[:1], {"type": "tool_use", "part": {"tool": "bash"}}, *ev[1:],
                                              {"type": "text", "part": {"text": "ok"}}])


def test_opencode_sums_requests_and_counts_calls(tmp_path):
    """each step_finish is one request with its own context (46k -> 113k in the ledger), so sums are not double counts"""
    _, u, _ = adapters.ADAPTERS["opencode"].extract(_oc_steps((1000, 0, 10), (100, 1000, 10), (50, 1100, 10)), tmp_path / "none")
    assert (u["model_calls"], u["model_calls_source"], u["tool_calls"], u["usage_scope"]) == (3, "derived", 1, "sum_of_requests")
    assert (u["input_fresh_tokens"], u["cache_read_tokens"], u["output_tokens"]) == (1150, 2100, 30)
    assert u["total_tokens"] == 1150 + 2100 + 30 and (u["first_request_tokens"], u["peak_context_tokens"]) == (1000, 1150)
    assert u["sources"]["input_fresh_tokens"] == "reported" and u["sources"]["output_tokens"] == "derived"
    assert u["sources"]["cache_write_tokens"] == "reported"  # opencode reports 0 explicitly


def test_codex_and_agy_never_invent_model_calls(tmp_path):
    _, cu, _ = adapters.ADAPTERS["codex"].extract((FIX / "codex.out").read_text(), tmp_path / "none")
    assert cu.get("model_calls") is None and cu["sources"]["cache_write_tokens"] == "unavailable"
    assert cu["sources"]["input_fresh_tokens"] == "derived" and isinstance(cu["tool_calls"], int)
    _, au, _ = adapters.ADAPTERS["agy"].extract((FIX / "agy.out").read_text(), tmp_path / "none")
    assert au.get("model_calls") is None and au["conversation_turns"] == 1 and "turns" not in au


def test_killed_run_keeps_the_tokens_it_already_streamed(tmp_path):
    out = _oc_steps((1000, 0, 10), (100, 1000, 10)) + '\n{"type":"step_start"}'   # killed mid-request
    for streamed in (out, out.encode()):                                         # subprocess hands bytes or str
        def slow(cmd, **kw):
            raise subprocess.TimeoutExpired(cmd, kw["timeout"], streamed)
        r = adapters.execute(AGENTS["opencode"], "p", tmp_path, write=False, timeout_s=1, run=slow)
        assert r.timed_out and r.usage["usage_partial"] is True and r.usage["model_calls"] == 2
        assert r.usage["total_tokens"] == 1000 + 10 + 100 + 1000 + 10


def test_opencode_runs_without_the_operators_global_config(tmp_path):
    seen = {}
    def fake(cmd, **kw):
        seen["cmd"] = cmd
        return subprocess.CompletedProcess(cmd, 0, "", "")
    adapters.execute(AGENTS["opencode"], "p", tmp_path, write=False, timeout_s=5, run=fake)
    env = next(c for c in seen["cmd"] if c.startswith("XDG_CONFIG_HOME="))
    assert env.split("=", 1)[1] != str(Path.home() / ".config")
    adapters.execute(AGENTS["codex"], "p", tmp_path, write=False, timeout_s=5, run=fake)
    assert not any(c.startswith("XDG_CONFIG_HOME=") for c in seen["cmd"])
