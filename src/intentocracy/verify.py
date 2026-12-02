"""Verification, failure attribution and evaluation records. Evidence dominates self-report."""
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from . import db, keys, sandbox
from .security import redact

FAILURE_TYPES = ["MODEL", "CONTEXT", "PROMPT", "SKILL", "TOOL", "ENVIRONMENT", "ROUTING", "DECOMPOSITION",
                 "VERIFICATION", "PERMISSION", "DEPENDENCY"]
HONEST_UNCERTAINTY = {"INSUFFICIENT_EVIDENCE", "BLOCKED"}
PROVIDER_ERRORS = ("timed out", "timeout", "not supported", "subscription", "unauthorized", "auth", "rate limit", "quota", "overloaded",
                   "429", "403", "401", "credit", "billing", "exhausted", "usage limit", "limit reached", "subscribe", "service unavailable", "502", "503", "504",
                   "connection reset", "connection refused", "econnrefused", "econnreset", "could not resolve host",
                   "network is unreachable")
MERIT_FAILURES = {"MODEL"}  # only these move an executor's reputation


def infer_checks(workdir: Path) -> list[str]:
    """Deterministic checks the project already defines. Child-project stack decides, not Intentocracy."""
    w = Path(workdir)
    if (w / "pyproject.toml").exists() or (w / "pytest.ini").exists() or (w / "tests").is_dir():
        if (w / "tests").is_dir() or (w / "pytest.ini").exists():
            return ["uv run pytest -q" if (w / "uv.lock").exists() else "python3 -m pytest -q"]
    if (w / "package.json").exists():
        try:
            if "test" in json.loads((w / "package.json").read_text()).get("scripts", {}):
                return ["npm test --silent"]
        except ValueError:
            pass
    if (w / "Package.swift").exists():
        return ["swift build"]
    if (w / "Cargo.toml").exists():
        return ["cargo test -q"]
    if (w / "go.mod").exists():
        return ["go test ./..."]
    return []


RAW_CHARS = 12000   # what the admission gate may read of a failing check's output (never persisted)


ALWAYS_PASS = re.compile(r"(\|\||;|&&)\s*(true|:|exit\s+0)\s*$|^\s*(true|:|exit\s+0)\s*$")


def weak_checks(cmds: list[str]) -> list[str]:
    """Checks that cannot fail (`... || true`, bare `true`): they prove nothing, so they never make a contract authoritative."""
    return [c for c in cmds if ALWAYS_PASS.search(c.strip())]


def discriminating(baseline: dict | None, after: dict | None) -> list[str]:
    """Checks that FAIL on the unchanged baseline and PASS now: the only evidence that distinguishes the requested change
    from the tree as it was. Empty = the checks would pass on an untouched tree (or no baseline exists)."""
    if not baseline or not after:
        return []
    before = {r["cmd"]: r["exit_code"] for r in baseline["results"]}
    return [r["cmd"] for r in after["results"] if r["exit_code"] == 0 and before.get(r["cmd"]) not in (0, None)]


ENV_OUTPUT = re.compile(r"command not found|unable to find utility|xcrun: error|could not resolve host|name resolution"
                        r"|no space left on device|operation not permitted|sandbox", re.I)
DEP_OUTPUT = re.compile(r"no matching distribution|could not find a version that satisfies|ERESOLVE|unable to resolve dependenc"
                        r"|could not resolve dependencies", re.I)


def _failing(checks):
    return [r for r in (checks or {}).get("results", []) if r["exit_code"] != 0]


def origin(failure: str | None, checks: dict | None, *, changed=()) -> str | None:
    """Where a failure came from, finer than the failure type, and what a retry can do about it:
    implementation_defect (the executor's own change breaks a check: repair it on its branch), no_implementation,
    no_result, unproven (nothing changed / checks cannot discriminate), unattainable_contract, verifier_cannot_run,
    verifier_environment (host toolchain/network), dependency, provider. None when there is no failure."""
    if failure is None:
        return None
    bad = _failing(checks)
    if failure == "VERIFICATION":
        if any(r["exit_code"] in (126, 127) for r in bad):
            return "verifier_cannot_run"
        return "unproven" if checks and checks["passed"] else "unattainable_contract"
    if failure == "ENVIRONMENT":
        return "verifier_environment" if bad else "provider"
    if failure == "DEPENDENCY":
        return "dependency"
    if failure == "MODEL":
        if bad:
            return "implementation_defect" if changed else "no_implementation"
        return "no_result"
    return failure.lower()


def run_checks(cmds: list[str], workdir: Path, timeout_s: int = 900, run=subprocess.run, keep_raw: bool = False) -> dict:
    results, t0 = [], time.monotonic()
    # parallel subtasks run the same checks at once: each call gets its own temp dir, and literal /tmp/ paths in the
    # commands (measured: `--e2e /tmp/e2eC.json`) are redirected into it so runs never overwrite each other's files
    tmp = tempfile.mkdtemp(prefix="intentocracy-check-")
    try:
        for cmd in cmds:
            results.append(_run_check(cmd, re.sub(r"(?<![\w.])/tmp/", tmp + "/", cmd), workdir, tmp, timeout_s, run, keep_raw))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    return {"passed": all(r["exit_code"] == 0 for r in results) if results else None, "results": results,
            "seconds": round(time.monotonic() - t0, 2)}


def _run_check(cmd: str, real: str, workdir: Path, tmp: str, timeout_s: int, run, keep_raw: bool) -> dict:
    s = time.monotonic()
    try:
        # pipefail: `build | tail` must not turn a failing build into success (bash is on every supported host)
        argv = ["/bin/bash", "-c", "set -o pipefail; " + real] if shutil.which("bash") else ["/bin/sh", "-c", real]
        argv = sandbox.check_argv(argv, workdir, tmp)
        p = run(argv, cwd=str(workdir), capture_output=True, text=True, timeout=timeout_s, stdin=subprocess.DEVNULL,
                env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1", "TMPDIR": tmp + "/", "TMP": tmp, "TEMP": tmp})
        out = keys.scrub(p.stdout + p.stderr)
        code, tail, raw = p.returncode, redact(out[-800:]), redact(out[-RAW_CHARS:])
    except subprocess.TimeoutExpired:
        code, tail, raw = None, f"timed out after {timeout_s}s", ""
    return {"cmd": cmd, "exit_code": code, "seconds": round(time.monotonic() - s, 2), "tail": tail,
            **({"raw": raw} if keep_raw else {})}


def _incomplete(exec_result, worker_return: dict | None) -> str | None:
    """A run that did not deliver a complete, parseable result is a failed attempt, not a Sovereign decision."""
    if worker_return is None:
        return "MODEL" if exec_result.final_text else "TOOL"  # explicit contract ignored vs. no output at all
    status = worker_return.get("STATUS")
    if status == "PARTIAL":
        return "PERMISSION" if exec_result.usage.get("permission_denials") else "MODEL"
    return "MODEL" if status == "FAILED" else None  # the worker itself reports it did not finish the job


def attribute(exec_result, worker_return: dict | None, checks: dict | None, *, write: bool = True,
              changed=(), authoritative: bool = False, require_change: bool = False) -> str | None:
    """Classify a failure before any reputation change. None = not a failure. `require_change`: an implementation task
    that would otherwise pass but left the tree untouched is VERIFICATION (unproven; the checks cannot tell the
    requested change from the baseline), never an accepted result."""
    failure = _attribute(exec_result, worker_return, checks, write=write, changed=changed, authoritative=authoritative)
    if failure is None and require_change and not changed and (worker_return or {}).get("STATUS") not in HONEST_UNCERTAINTY:
        return "VERIFICATION"
    return failure


def _attribute(exec_result, worker_return: dict | None, checks: dict | None, *, write: bool, changed, authoritative: bool):
    """`authoritative`: the acceptance contract
    is fully machine-verifiable, so passing checks outrank whatever the worker reported."""
    if exec_result.error:
        e = exec_result.error.lower()
        if exec_result.timed_out or e.startswith("missing binary") or any(k in e for k in PROVIDER_ERRORS):
            return "ENVIRONMENT"
        return "TOOL"
    if authoritative and checks and checks["passed"]:
        return None  # executor_report (even an unparseable one) is evidence, not acceptance authority
    status = (worker_return or {}).get("STATUS")
    if status in HONEST_UNCERTAINTY and not changed:  # honest uncertainty is never punished
        return "PERMISSION" if exec_result.usage.get("permission_denials") else None
    if checks:
        if checks["passed"]:
            if (worker_return or {}).get("STATUS") == "PARTIAL":
                return None  # verified by evidence the worker did not produce: not a failure, not yet attested
            return _incomplete(exec_result, worker_return)  # passing checks never complete an unparsed run
        # VERIFICATION is reserved for a verifier that is broken or untrustworthy. A check that ran and said
        # "no" is an ordinary rejected artifact (retriable); a timeout is the artifact failing to finish.
        if any(r["exit_code"] in (126, 127) for r in checks["results"]):
            return "VERIFICATION"  # the check itself could not execute
        if not write:
            return "VERIFICATION"  # criterion unattainable under a read-only mandate: untrustworthy verification
        out = " ".join(r["tail"] for r in _failing(checks))
        if ENV_OUTPUT.search(out):
            return "ENVIRONMENT"   # the host could not run the check: nothing the executor can fix, nothing it is blamed for
        if DEP_OUTPUT.search(out):
            return "DEPENDENCY"
        return "MODEL"
    if (incomplete := _incomplete(exec_result, worker_return)):
        return incomplete
    if status == "FAILED":
        return "MODEL"
    return None


def execution_status(exec_result, worker_return: dict | None) -> str:
    if exec_result.timed_out:
        return "timeout"
    if exec_result.error:
        return "error"
    return "completed" if worker_return is not None else "unparsed"


def verification_status(checks: dict | None) -> str:
    return "not_run" if checks is None else ("passed" if checks["passed"] else "failed")


def acceptance(*, execution: str, verification: str, failure: str | None, worker_status: str | None,
               auto_accept: bool, authoritative: bool = False) -> tuple[bool | None, str | None]:
    """Execution, verification and acceptance stay independent, and acceptance is decided by evidence alone: never by
    a routing prediction (p_accept, priors, merit). Automatic acceptance needs a COMPLETED execution whose worker
    reported DONE and either passing checks or (low risk) supporting self-report. An incomplete run is a failed
    attempt (the Steward retries it). Only a finished run that nothing deterministic can verify waits for the Sovereign."""
    if failure:
        return False, "deterministic" if verification == "failed" else "runtime"
    if authoritative and verification == "passed" and execution in ("completed", "unparsed"):
        return True, "deterministic"  # fully machine-verifiable contract met: DONE/PARTIAL/FAILED wording is irrelevant
    if worker_status in HONEST_UNCERTAINTY:
        return False, "self_report"
    if verification == "passed" and execution == "completed" and worker_status == "PARTIAL":
        return None, None  # deterministic criteria met, worker unattested: independent review decides, not a retry
    if execution != "completed" or worker_status != "DONE":
        return False, "runtime"
    if verification == "passed":
        return True, "deterministic"
    if verification == "not_run" and auto_accept:
        return True, "self_report"
    return None, None


def counts_for_merit(failure: str | None, checks: dict | None) -> bool:
    """Only a failed deterministic check (or a human verdict, elsewhere) moves an executor's reputation."""
    return failure in MERIT_FAILURES and checks is not None and checks["passed"] is False


def cost_vector(exec_result, *, prompt: str, verification_s: float, orchestration_ms: int, retries: int = 0) -> dict:
    u = exec_result.usage
    return {
        "telemetry": u.get("telemetry"),  # only `usage/2` rows teach the economic router
        "wall_time_s": round(exec_result.wall_time_s, 3),
        **{k: u.get(k) for k in ("input_fresh_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens",
                                 "reasoning_tokens", "total_tokens", "total_source")},
        "monetary_known_usd": u.get("monetary_known_usd"),
        "monetary_estimated_usd": u.get("monetary_estimated_usd"),
        "compute_time_s": None,
        "verification_cost_s": verification_s,
        "retry_count": retries,
        "human_attention": 0,
        "context_transfer_tokens": len(prompt) // 4,
        "orchestration_ms": orchestration_ms,
    }


def record_evaluation(conn, run_id: str, evaluator_type: str, passed: bool, *, evidence: dict | None = None,
                      failure_type: str | None = None, counts_for_merit: bool = False, evaluator_id=None,
                      score=None) -> str:
    eid = db.new_id("evl")
    if counts_for_merit or evaluator_type == "human":
        # one merit vote per run: a later, better-informed verdict (human, scope check, integration) supersedes the
        # earlier one instead of adding a contradictory win+loss for the same attempt
        conn.execute("UPDATE evaluations SET counts_for_merit=0 WHERE run_id=? AND counts_for_merit=1", (run_id,))
    conn.execute(
        """INSERT INTO evaluations(eval_id, run_id, evaluator_type, evaluator_id, passed, score, evidence, failure_type,
                                   counts_for_merit, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)""",
        (eid, run_id, evaluator_type, evaluator_id, int(passed), score, db.dumps(evidence or {}), failure_type,
         int(counts_for_merit), db.now()),
    )
    if failure_type:
        conn.execute("INSERT INTO failures(failure_id, run_id, failure_type, root_cause, created_at) VALUES (?,?,?,?,?)",
                     (db.new_id("fai"), run_id, failure_type, db.dumps(evidence or {})[:2000], db.now()))
    conn.commit()
    return eid


def report_conflict(worker_status: str | None, verification: str, accepted: bool | None) -> bool:
    """The executor's self-report contradicts the authoritative checks (DONE vs failed, or not-DONE vs accepted on
    passing checks). Recorded for calibration; never a reason to retry or to trust the report."""
    if verification == "failed":
        return worker_status == "DONE"
    return accepted is True and verification == "passed" and worker_status != "DONE"  # None = unparsed reply
