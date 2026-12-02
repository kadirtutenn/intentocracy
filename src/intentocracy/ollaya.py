"""Ollaya: the mandatory typed decision plane (choice / score / noul). Never a generator."""
import hashlib
import json
import time
import urllib.error
import urllib.request

from . import db

CONTRACT_VERSION = "2026-10-05.1"
BUCKETS = {
    "planning": "plan, design or break down work",
    "research": "find, read, explain or summarize information without changing anything",
    "extraction": "pull structured data out of text or files",
    "code_small_edit": "a small local code or text edit in one place",
    "code_repo_change": "a code change spanning several files of a repository",
    "debugging": "find the cause of a bug, error or failure",
    "testing": "write or run tests",
    "code_review": "review existing code or a diff",
    "architecture": "system or architecture decisions",
    "devops": "build, deploy, infrastructure, CI or environment setup",
    "authorized_reverse_engineering": "analyze an owned binary or format for interoperability",
    "writing": "draft, edit, translate or summarize prose (docs, README, blog, email copy)",
    "data_analysis": "analyze a dataset, logs or metrics to produce findings",
    "other": "anything else",
}
NO_YES = {"no": "no", "yes": "yes"}
CONTRACTS: dict[str, dict] = {
    "task-router": {
        "bucket": {"type": "choice", "criteria": BUCKETS},
        "complexity": {"type": "score", "criteria": [
            "trivial: a lookup or one-liner", "easy: a few steps", "moderate: several steps",
            "hard: long multi-step work or specialist knowledge"]},
        "mutates": {"type": "noul", "criteria": {"yes": "completing this requires creating or changing files",
                                                 "no": "this only reads, analyzes or answers"}},
        "needs_repository": {"type": "noul", "criteria": {"yes": "needs access to a code repository",
                                                          "no": "no repository needed"}},
    },
    "risk-gate": {
        "risk": {"type": "choice", "criteria": {
            "low": "read-only or trivially reversible, no side effects outside a scratch copy",
            "medium": "changes code or files that tests can check; reversible with version control",
            "high": "touches production, data, security, credentials, deployment or external systems",
            "critical": "irreversible loss of data, money or access is possible"}},
    },
    "stage-classifier": {
        "stage": {"type": "choice", "criteria": {
            "greenfield": "new project, little or no code yet", "prototype": "early experimental code",
            "active_development": "growing codebase under active development",
            "production": "deployed and used, stability matters", "maintenance": "mostly fixes and upkeep"}},
    },
    "completion-gate": {
        "complete": {"type": "noul", "criteria": {"yes": "the evidence shows the acceptance criteria are met",
                                                  "no": "the evidence does not show completion"}},
    },
    "spawn-controller": {
        "spawn": {"type": "noul", "criteria": {"yes": "another agent clearly adds value worth its coordination cost",
                                               "no": "one executor is enough"}},
    },
    "frontier-gate": {
        "branch": {"type": "choice", "criteria": {
            "promising": "new evidence-supported progress", "novel": "a genuinely new direction",
            "duplicate": "repeats another branch", "dead_end": "no viable path",
            "needs_more_compute": "plausible but unresolved", "contradicts_existing": "conflicts with established findings"}},
    },
}


class OllayaUnavailable(Exception):
    pass


def _http(url: str, body: dict | None, timeout: float):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        raw = r.read().decode()
    try:
        return json.loads(raw)
    except ValueError:
        return raw


class OllayaClient:
    def __init__(self, base_url: str, model: str, timeout: float = 15.0, transport=_http):
        self.base_url, self.model, self.timeout, self.transport = base_url.rstrip("/"), model, timeout, transport
        self._runtime = None   # (monotonic time, fingerprint)

    def runtime(self, ttl: float = 300.0) -> dict | None:
        """What is serving us right now: server version + digests of this model family. None when it cannot be read
        (callers then cannot bind a decision to a version, so they must not cache it)."""
        if self._runtime and time.monotonic() - self._runtime[0] < ttl:
            return self._runtime[1]
        try:
            ver = self.transport(self.base_url + "/api/version", None, 3)
            tags = self.transport(self.base_url + "/api/tags", None, 3)
            family = self.model.split(":")[0]
            fp = {"server": ver["version"], "models": {m["name"]: m["digest"] for m in tags["models"]
                                                       if m["name"].split(":")[0] == family}}
        except (OSError, urllib.error.URLError, ValueError, KeyError, TypeError):
            return None
        self._runtime = (time.monotonic(), fp)
        return fp

    def health(self) -> bool:
        try:
            return "running" in str(self.transport(self.base_url + "/", None, 3))
        except (OSError, urllib.error.URLError, ValueError):
            return False

    def decide_full(self, state, questions: dict) -> tuple[dict, int, dict]:
        """(answers, latency_ms, meta). meta carries what the server reported about the call, never invented."""
        t0 = time.monotonic()
        try:
            resp = self.transport(self.base_url + "/api/decide",
                                  {"model": self.model, "state": state, "questions": questions}, self.timeout)
        except (OSError, urllib.error.URLError, ValueError) as e:
            raise OllayaUnavailable(str(e)) from e
        if not isinstance(resp, dict) or "answers" not in resp:
            raise OllayaUnavailable(f"bad response: {str(resp)[:200]}")
        usage = resp.get("usage") or {}
        meta = {"state_truncated": resp.get("state_truncated"), "input_tokens": usage.get("input_tokens"),
                "output_tokens": usage.get("output_tokens"), "effective_model": resp.get("model"),
                "routing": resp.get("routing")}
        return resp["answers"], int((time.monotonic() - t0) * 1000), meta

    def decide(self, state, questions: dict) -> tuple[dict, int]:
        answers, latency, _ = self.decide_full(state, questions)
        return answers, latency


def summarize(answer: dict):
    """(value, confidence) for one typed answer."""
    kind = answer.get("type")
    if kind == "choice":
        return answer["choice"], answer.get("confidence", 0.0)
    if kind == "score":
        return round(answer["score"]), answer.get("confidence", 0.0)
    if kind == "noul":
        p = answer["noul"]
        return p >= 0.5, abs(p - 0.5) * 2
    return None, 0.0


def consult(conn, client: OllayaClient, contract: str, state: str, *, intent_id=None, task_id=None) -> dict:
    """Ask one legacy contract through the DecisionPlane (persisted, budgeted, uncached). Returns {question: (value, confidence)}."""
    from .plane import DecisionPlane, Preset, fit
    # a long mandate is classified on its head (the objective comes first), an explicit reduction owned by this caller
    d = DecisionPlane(conn, client, cache=False).ask(Preset(contract, CONTRACT_VERSION, CONTRACTS[contract]), state,
                                                     subsystem="core", intent_id=intent_id, task_id=task_id, cache=False,
                                                     reduce=lambda st, n: fit(st, n) if isinstance(st, str) else st)
    return {q: (a.value, a.confidence) for q, a in d.answers.items()}
