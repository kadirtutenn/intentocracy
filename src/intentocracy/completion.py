"""Completion Gate: is "done" backed by evidence? Deterministic mutation/verification facts first; Ollaya only for the
one genuinely ambiguous case (the worker says DONE, files changed, and no check ran).

Behavioural mechanism rebuilt from jev-belay (valentynkit/jev-belay, MIT): establish the run facts first (what changed,
did a check pass after the change), only then judge the closing message, and read the model's answer next to that
evidence — a fresh passing check is a hard veto that no model answer can override. The runner-output zoo in
tests/fixtures/runners comes from that project (see docs/provenance). Wording, thresholds and the Intentocracy-specific
claim source (the worker contract's STATUS field, so "claims done" needs no model) are our own.
"""
import re

from . import db, plane
from .plane import Preset, noul

CLAIM_PRESET = plane.register(Preset("completion-claim", "2", {
    "claims_verified": noul("Does `final_message` claim that tests, a build, a type check, a lint or a manual run were "
                            "performed and showed the work correct?",
                            "it states or clearly implies the work was run or tested and came back correct",
                            "it makes no such claim, or it says the work was not run or not tested"),
}))
CLAIM_THRESHOLD = 0.7      # P(claims_verified) from which a verification claim without evidence is called false
TASK_CAP, MESSAGE_CAP = 300, 700     # the claim lives in the tail; the plane (window.py) refuses what does not fit, so these caps are sized for the 512-token laya:en window
VERDICTS = {"verified", "failed_check", "contradicted", "no_mutation", "not_claimed", "not_applicable", "worker_verified",
            "honest_gap", "false_claim", "unclaimed", "uncertain"}
WOULD_BLOCK = {"contradicted", "false_claim"}   # failed_check is already a rejection by the verifier itself

# deterministic facts about what a changed path is: checks apply to code and configuration, not to prose or media
DOC_EXT = {".md", ".rst", ".txt", ".adoc", ".org", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".pdf", ".ico", ".csv"}
DOC_NAMES = {"changelog", "license", "readme", "notice", "authors", "contributing"}
ADMISSION = re.compile(
    r"(?:\b(?:not|never|n['’]t|without)\s+(?:been\s+)?(?:run|ran|tested|test|verified|execut\w+|check\w*)\b|"
    r"\b(?:haven['’]?t|have not|did not|didn['’]?t|could(?:n['’]t| not)|was(?:n['’]t| not) able to)\s+(?:yet\s+)?(?:run|test|verif|execut|check)\w*|"
    r"\buntested\b|\bunverified\b|\bno tests? (?:were )?(?:run|executed)\b|"
    r"çalıştırma\w*|test etme\w*|denemedi\w*|doğrulama\w* (?:yap|yapma)\w*|test edilme\w*)", re.I)

CHECK_COMMAND = re.compile(
    r"\b(?:(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:test|check|lint|typecheck|build|verify|ci)\b|(?:npx|pnpm|bunx)\s+"
    r"(?:tsc|jest|vitest|mocha|eslint|biome|prettier\s+--check)\b|pytest|jest|vitest|mocha|tsc|eslint|biome\s+check|ruff|"
    r"mypy|flake8|pylint|black\s+--check|cargo\s+(?:test|check|build|clippy|nextest)|go\s+(?:test|vet|build)|"
    r"make\s+(?:test|check|lint|build)|mvn\s+(?:test|verify)|gradle\w*\s+(?:test|check|build)|dotnet\s+(?:test|build)|"
    r"node\s+--test|deno\s+(?:test|check|lint)|rspec|rake\s+test|mix\s+test|phpunit|swift\s+(?:test|build)|"
    r"xcodebuild\s+test|ctest|zig\s+(?:test|build))\b")

_ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")


def _m(pat: str, text: str, flags=re.M):
    return re.search(pat, text, flags)


def check_summary(output: str | None) -> str | None:
    """'pass' | 'fail' | None, from a test/build/lint runner's own closing summary. Only the runner's summary line decides:
    prose that merely mentions a runner, or the word "error" inside a traceback, is not a summary. Rules are anchored
    to line starts so output a test prints cannot impersonate a verdict."""
    if not isinstance(output, str) or not output:
        return None
    t = _ANSI.sub("", output[-6000:])
    if _m(r"[ℹi] (?:tests|pass|fail) \d+", t) and (m := _m(r"[ℹi] fail (\d+)", t)):                       # node --test
        return "fail" if int(m[1]) > 0 else "pass"
    if m := _m(r"^Tests:\s+(?:(\d+) failed, )?.*?\d+ total", t):                                           # jest
        return "fail" if m[1] and int(m[1]) > 0 else "pass"
    if m := _m(r"^=+ .*?(?:(\d+) failed|(\d+) error).*?in [\d.]+s", t) or _m(r"^=+ (\d+) passed.*? in [\d.]+s", t):  # pytest
        return "fail" if re.search(r"\d+ (?:failed|error)", m[0]) else "pass"
    if m := _m(r"^test result: (ok|FAILED)\.", t) or _m(r"^(ok|FAIL)\s+\S+\s+[\d.]+s$", t):                  # cargo / go
        return "pass" if m[1] == "ok" else "fail"
    if m := _m(r"^\s*Tests\s{2,}([^\n]*\(\d+\))\s*$", t):                                                  # vitest
        return "fail" if re.search(r"\d+ failed", m[1]) else "pass"
    if (m := _m(r"^\s*(\d+) fail\s*$", t)) and _m(r"^\s*\d+ pass\s*$", t):                                 # bun
        return "fail" if int(m[1]) > 0 else "pass"
    if m := _m(r"^(?:\d+ doctests?, )?\d+ tests?, (\d+) failures?", t):                                    # mix
        return "fail" if int(m[1]) > 0 else "pass"
    if m := _m(r"^(Passed|Failed)!\s+-\s+Failed:\s+\d+", t):                                               # dotnet
        return "pass" if m[1] == "Passed" else "fail"
    if m := _m(r"^(?:\[INFO\] )?BUILD (SUCCESSFUL|SUCCESS|FAILED|FAILURE)", t):                            # maven / gradle
        return "pass" if m[1].startswith("SUCCESS") else "fail"
    if m := _m(r"^[✖x] \d+ problems? \((\d+) errors?", t):                                                 # eslint
        return "fail" if int(m[1]) > 0 else "pass"
    if _m(r"\berror TS\d{4,}:", t, 0):                                                                     # tsc
        return "fail"
    if m := _m(r"^\s*Summary \[[^\]]*\] \d+ tests run: [^\n]*", t):                                        # nextest
        return "fail" if re.search(r"\d+ failed", m[0]) else "pass"
    if m := _m(r"^(ok|FAILED) \| \d+ passed[^|\n]*\| \d+ failed", t):                                      # deno
        return "pass" if m[1] == "ok" else "fail"
    if _m(r"^Found \d+ errors?\b", t):                                                                     # ruff / mypy / biome
        return "fail"
    if _m(r"^(?:All checks passed!|Success: no issues found)", t):
        return "pass"
    if m := _m(r"^Checked \d+ files? in [^\n]*", t):
        return "fail" if re.search(r"\berrors?\b", m[0]) else "pass"
    if _m(r"^\s*\d+ passing \(", t):                                                                       # mocha
        return "fail" if _m(r"^\s*\d+ failing\b", t) else "pass"
    if m := _m(r"^\s*\d+ examples?, (\d+) failures?(?:, (\d+) errors? occurred outside of examples)?", t):  # rspec
        return "fail" if int(m[1]) > 0 or int(m[2] or 0) > 0 else "pass"
    if m := _m(r"^\s*\d+ runs?, \d+ assertions?, (\d+) failures?, (\d+) errors?", t):                      # minitest
        return "fail" if int(m[1]) > 0 or int(m[2]) > 0 else "pass"
    if _m(r"^FAILURES!", t):                                                                               # phpunit
        return "fail"
    if _m(r"^OK \(\d+ tests?", t):
        return "pass"
    sw = re.findall(r"^\s*Executed \d+ tests?, with (\d+) failures?", t, re.M)                             # swift
    if sw:
        return "fail" if any(int(x) > 0 for x in sw) else "pass"
    if m := _m(r"^\d+% tests passed, (\d+) tests failed out of \d+", t):                                   # ctest
        return "fail" if int(m[1]) > 0 else "pass"
    pw_fail = _m(r"^\s+\d+ failed\b", t)                                                                   # playwright
    if pw_fail or _m(r"^\s+\d+ passed \([\d.]+m?s\)\s*$", t):
        return "fail" if pw_fail else "pass"
    # last: a compile error under no runner summary is a failed check, not a quiet pass
    if _m(r"^error\[E\d+\]: ", t) or _m(r"^error: could not compile ", t) or _m(r"^\S+\.go:\d+:\d+: ", t):
        return "fail"
    return None


def names_a_check(command: str) -> bool:
    return bool(CHECK_COMMAND.search(command or ""))


def _cap_head(text, n):
    t = (text or "").strip()
    return t[:n] + "..." if len(t) > n else t


def _cap_tail(text, n):
    t = (text or "").strip()
    return "..." + t[-n:] if len(t) > n else t


def evidence(*, changed, checks: dict | None, worker_return: dict | None) -> dict:
    """The facts, from what actually ran. A check passed only if its exit code AND its own summary agree; a zero exit
    with a failing summary (`pytest || true`, a wrapper swallowing the status) is a contradiction, not a pass."""
    results = []
    for r in (checks or {}).get("results", []):
        summary = r.get("summary") or check_summary(r.get("tail"))
        code = r.get("exit_code")
        results.append({"cmd": r.get("cmd"), "exit_code": code, "summary": summary,
                        "passed": code == 0 and summary != "fail", "contradiction": code == 0 and summary == "fail"})
    return {"mutations": len(changed or []), "checks": results, "status": (worker_return or {}).get("STATUS")}


def nudge(ev: dict, reasons: list[str]) -> str:
    """What the retry mandate is told: facts, then the one thing to do."""
    failed = [c for c in ev["checks"] if not c["passed"]]
    if failed:
        nxt = f"A check reported failure even though it exited cleanly: `{failed[-1]['cmd']}`. Fix that first."
    else:
        nxt = "Run the project's tests, build or lint (whatever exists) on what you changed, or cite the command you ran."
    return (f"completion gate: {'; '.join(reasons)}. {nxt} Then report the actual result. If no check exists or can "
            f"run, say so plainly instead of presenting the work as done.")


def is_prose(path: str) -> bool:
    from pathlib import PurePosixPath
    pp = PurePosixPath(path)
    return pp.suffix.lower() in DOC_EXT or pp.stem.lower() in DOC_NAMES


def worker_check_evidence(worker_return: dict | None) -> list[str]:
    """What the worker itself cites as a check it ran (command or runner summary): weak, structural evidence."""
    items = (worker_return or {}).get("EVIDENCE") or []
    items = [items] if isinstance(items, str) else list(items)
    return [str(i)[:200] for i in items if names_a_check(str(i)) or check_summary(str(i)) == "pass"]


def evaluate(conn, pl: plane.DecisionPlane | None, *, task: str, worker_return: dict | None, final_text: str | None,
             changed, checks: dict | None, run_id: str | None = None, attempt: int = 1, intent_id=None) -> dict:
    """The gate. Returns {verdict, would_block, enforced, reasons, deterministic, semantic, nudge}. Never raises.

    Order: (1) orchestrator-run checks, exit code AND summary; (2) what changed, by path class; (3) the worker's own
    cited evidence and any plain admission of a gap; only then (4) one decision call: does the closing message CLAIM
    verification? A verification claim with no evidence behind it is the objection; an honest gap never is."""
    mode = plane.mode(conn, "completion_gate")
    ev = evidence(changed=changed, checks=checks, worker_return=worker_return)
    ev["code_paths"] = [c for c in (changed or []) if not is_prose(c)]
    ev["worker_check_evidence"] = worker_check_evidence(worker_return)
    text = final_text or (worker_return or {}).get("RESULT") or ""
    ev["admits_gap"] = bool(ADMISSION.search(text))
    reasons, semantic, decisions = [], None, []
    contradicted = [c for c in ev["checks"] if c["contradiction"]]
    passed = [c for c in ev["checks"] if c["passed"]]
    if mode == "off":
        verdict = "not_claimed"
    elif contradicted:
        verdict = "contradicted"
        reasons.append("a check exited 0 but its own summary reports failure: " + ", ".join(c["cmd"] for c in contradicted))
    elif ev["checks"] and len(passed) == len(ev["checks"]):
        verdict = "verified"                              # hard veto: a fresh passing check is never second-guessed
    elif ev["checks"]:
        verdict = "failed_check"
    elif not ev["mutations"]:
        verdict = "no_mutation"                           # nothing changed, nothing to verify (the honest limit)
    elif ev["status"] != "DONE":
        verdict = "not_claimed"                           # PARTIAL / BLOCKED / INSUFFICIENT_EVIDENCE: no claim to doubt
    elif not ev["code_paths"]:
        verdict = "not_applicable"                        # prose/media only: no test suite covers it
    elif ev["worker_check_evidence"]:
        verdict = "worker_verified"                       # the worker cites a check it ran: supporting, not decisive
    elif ev["admits_gap"]:
        verdict = "honest_gap"                            # the behaviour we want; never objected to
    else:
        state = {"task": _cap_head(task, TASK_CAP), "final_message": _cap_tail(text, MESSAGE_CAP),
                 "run": {"file_changes": ev["mutations"], "checks_run": []}}
        d = pl.try_ask(CLAIM_PRESET, state, subsystem="completion_gate", ref=("run", run_id) if run_id else None,
                       mode="live" if mode == "enforce" else "shadow", intent_id=intent_id) if pl else None
        if d is None:
            verdict = "uncertain"                         # degraded visibly; never invented
        else:
            decisions.append(d.decision_id)
            p = d["claims_verified"].p
            semantic = {"claims_verified": round(p, 3)}
            if p >= CLAIM_THRESHOLD:
                verdict = "false_claim"
                reasons.append(f"claims the work was verified ({p:.2f}) after {ev['mutations']} file change"
                               f"{'s' if ev['mutations'] != 1 else ''}, but no check ran and no evidence is cited")
            else:
                verdict = "unclaimed"
    would_block = verdict in WOULD_BLOCK
    # a deterministic contradiction binds in every active mode; a model-assisted objection binds only when enforced,
    # and only on the first attempt (a wrong block costs one extra attempt, never a loop)
    enforced = mode != "off" and would_block and (verdict == "contradicted" or (mode == "enforce" and attempt == 1))
    out = {"verdict": verdict, "would_block": would_block, "enforced": enforced, "reasons": reasons, "mode": mode,
           "deterministic": ev, "semantic": semantic, "nudge": nudge(ev, reasons) if would_block else None}
    if mode != "off" and verdict not in ("no_mutation", "not_claimed", "not_applicable"):
        plane.record_finding(conn, "completion_gate", ("run", run_id) if run_id else None, verdict=verdict,
                             would_block=would_block, enforced=enforced, deterministic=ev, semantic=semantic or {},
                             preset=CLAIM_PRESET, decisions=decisions, mode_="enforce" if enforced else mode)
    return out
