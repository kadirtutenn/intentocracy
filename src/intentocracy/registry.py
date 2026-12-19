"""Capability discovery: what is installed, which models it can actually use, and how healthy it is.

An agent is a (runtime, role, model) triple: `claude:default@sonnet`, `opencode:plan@opencode/big-pickle`.

`enforces` lists the permission modes the runtime itself (not the model) can hold:
  "read"  - the runtime guarantees no writes,
  "write" - the runtime confines writes to the working directory.
Agents that enforce nothing may only take low-risk work inside a disposable worktree.

`tier` is a deterministic cost prior (1 cheap .. 4 frontier) used only until measured cost exists,
and to keep frontier models out of exploration (they are an escalation path, not a default).
"""
import json
import os
import re
import shutil
import subprocess
from pathlib import Path

from . import db, sandbox

CLAUDE_MODELS = [("haiku", 1), ("sonnet", 2), ("opus", 3), ("fable", 4)]
CODEX_TIERS = {"luna": 1, "terra": 2, "sol": 3}
CODEX_CACHE = Path("~/.codex/models_cache.json").expanduser()
OPENCODE_INTERNAL = {"compaction", "summary", "title"}
OPENCODE_ENFORCES = {"plan": ["read"]}  # OpenCode itself denies edits to its plan agent
RUNTIMES = {
    "claude": {"display": "Claude Code", "provider": "anthropic", "enforces": ["read", "write"]},
    "codex": {"display": "Codex CLI", "provider": "openai", "enforces": ["read", "write"]},
    "opencode": {"display": "OpenCode", "provider": "opencode", "enforces": []},
    "agy": {"display": "Antigravity CLI", "provider": "google", "enforces": []},
}
CAPABILITIES = ["code", "repository", "shell", "planning", "research"]


def _first_line(run, cmd) -> str | None:
    try:
        out = run(cmd, capture_output=True, text=True, timeout=20, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if out.returncode != 0:
        return None
    text = (out.stdout or out.stderr).strip()
    return text.splitlines()[0] if text else ""


def opencode_agents(run) -> list[str]:
    """Primary agents (roles). opencode 1.x: `agent list` text; 2.x removed it for `debug agents` (JSON). A listing that fails or
    parses to nothing falls back to the two stock roles: an empty answer must never withdraw every variant (ADR-024)."""
    def ask(*cmd):
        try:
            return run(["opencode", *cmd], capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL).stdout or ""
        except (OSError, subprocess.TimeoutExpired):
            return ""
    names = re.findall(r"^(\S+) \(primary\)", ask("agent", "list"), re.M)
    if not names:
        try:
            names = [a["id"] for a in json.loads(ask("debug", "agents")) if a.get("mode") == "primary" and not a.get("hidden")]
        except (ValueError, TypeError, KeyError):
            names = []
    return [n for n in names if n not in OPENCODE_INTERNAL] or ["build", "plan"]


def opencode_models(run, providers: tuple[str, ...]) -> list[str]:
    """Models `opencode models` lists for the given providers (one `provider/model` per line)."""
    try:
        out = run(["opencode", "models"], capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL).stdout
    except Exception:  # noqa: BLE001 - a failing listing must not break discovery
        return []
    return [ln.strip() for ln in (out or "").splitlines() if ln.strip().split("/", 1)[0] in providers and "/" in ln]


def opencode_windows(run) -> dict[str, int]:
    """`provider/model` -> context window, from `opencode models --verbose` (a header line, then the model's JSON)."""
    try:
        out = run(["opencode", "models", "--verbose"], capture_output=True, text=True, timeout=60,
                  stdin=subprocess.DEVNULL).stdout or ""
    except Exception:  # noqa: BLE001 - a failing listing must not break discovery
        return {}
    dec, found = json.JSONDecoder(), {}
    for m in re.finditer(r"^(\S+/\S+)\n(?=\{)", out, re.M):
        try:
            found[m.group(1)] = int(dec.raw_decode(out, m.end())[0]["limit"]["context"])
        except (ValueError, KeyError, TypeError):
            continue
    return found


def codex_windows(cache: Path = CODEX_CACHE) -> dict[str, int]:
    try:
        return {m["slug"]: m["context_window"] for m in json.loads(cache.read_text())["models"] if m.get("context_window")}
    except (OSError, ValueError, KeyError):
        return {}


def codex_models(cache: Path = CODEX_CACHE) -> list[tuple[str, int]]:
    try:
        models = json.loads(cache.read_text())["models"]
    except (OSError, ValueError, KeyError):
        return []
    out = []
    for m in models:
        if m.get("visibility") == "list":
            tier = next((t for k, t in CODEX_TIERS.items() if k in m["slug"]), 2)
            out.append((m["slug"], tier))
    return out


def agy_models(run) -> list[dict]:
    """Models `agy models` lists (`id<TAB>name` per line)."""
    try:
        out = run(["agy", "models"], capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL).stdout
    except Exception:  # noqa: BLE001 - a failing listing must not break discovery
        return []
    return [{"id": a, "name": b} for a, _, b in (ln.partition("\t") for ln in (out or "").splitlines()) if b]


EFFORT_TIER = {"high": 1, "xhigh": 2}   # reasoning effort multiplies tokens and time: high/xhigh variants cost a tier more


def agy_tier(model_id: str) -> int:
    base = 3 if "opus" in model_id else 2 if ("pro" in model_id or "sonnet" in model_id) else 1
    return min(3, base + EFFORT_TIER.get(model_id.rsplit("-", 1)[-1], 0))


def variants(cli: str, run, env=os.environ, codex_cache: Path = CODEX_CACHE) -> list[tuple[str, str, int]]:
    """(role, model, tier) combinations worth registering for a runtime."""
    if cli == "claude":
        return [("default", m, t) for m, t in CLAUDE_MODELS]
    if cli == "codex":
        return [("default", m, t) for m, t in codex_models(codex_cache)]
    if cli == "opencode":
        if env.get("INTENTOCRACY_OPENCODE_MODELS"):   # explicit list wins; otherwise every model the providers offer
            models = [m.strip() for m in env["INTENTOCRACY_OPENCODE_MODELS"].split(",") if m.strip()]
        else:
            provs = tuple(p.strip() for p in env.get("INTENTOCRACY_OPENCODE_PROVIDERS", "opencode,opencode-go").split(",") if p.strip())
            models = opencode_models(run, provs) or ["opencode/big-pickle"]
        return [(role, m, 1) for role in opencode_agents(run) for m in models]
    if cli == "agy":
        return [("default", "default", 2)] + [("default", m["id"], agy_tier(m["id"])) for m in agy_models(run)]
    return []


def observe(which=shutil.which, run=subprocess.run, env=os.environ, codex_cache: Path = CODEX_CACHE) -> list[dict]:
    found = []
    for cli, meta in RUNTIMES.items():
        if not which(cli):
            continue
        version = _first_line(run, [cli, "--version"])
        # known context windows; claude reports its own per run (usage.context_window), agy lists none
        win = codex_windows(codex_cache) if cli == "codex" else opencode_windows(run) if cli == "opencode" else {}
        for role, model, tier in variants(cli, run, env, codex_cache):
            enforces = OPENCODE_ENFORCES.get(role, []) if cli == "opencode" else meta["enforces"]
            if cli in sandbox.STATE_DIRS and sandbox.available():
                enforces = ["read", "write"]  # OS sandbox confines writes to the mandate's workdir
            found.append({"agent_id": f"{cli}:{role}@{model}", "adapter": cli,
                          "display_name": f"{meta['display']} {role} ({model})", "provider": meta["provider"],
                          "model": model, "version": version, "enforces": enforces, "source": which(cli),
                          "metadata": {"role": role, "tier": tier,
                                       **({"context_window": win[model]} if model in win else {})}})
    return found


STATUSES = ["healthy", "unhealthy", "unsupported", "quota_unavailable", "temporarily_failed", "not_installed"]
UNVERIFIED = "unverified: awaiting an execution probe"
RETRY_AFTER_MIN = 15  # temporarily_failed agents are re-probed after this cool-down
_RULES = [  # provider error text -> status (measured: codex 400 "not supported", claude "requires usage credits")
    ("unsupported", r"not supported|model not found|unknown model|invalid model|does not exist|no such model|"
                    r"not available (?:for|on) (?:your|this) (?:account|plan)|unsupported model|"
                    r"requires a newer version|upgrade to the latest"),
    ("quota_unavailable", r"credit|subscription|quota|billing|payment required|\b402\b|usage limit|insufficient_quota|"
                          r"plan (?:does not|doesn't) include|api key|authentication_error|\b401\b"),
    ("temporarily_failed", r"rate.?limit|\b429\b|overloaded|\b529\b|\b50[234]\b|timed? ?out|timeout|network|"
                           r"connection|temporar|unavailable"),
]


def classify_failure(error: str | None) -> str:
    import re
    text = (error or "").lower()
    for status, pattern in _RULES:
        if re.search(pattern, text):
            return status
    return "unhealthy"


def quota_reset_at(reason: str) -> str | None:
    """"Resets in 138h6m35s" -> the instant the provider says the allowance returns; None when the text names no window."""
    from datetime import datetime, timedelta, timezone
    m = re.search(r"resets? in (?:(\d+)h)?(?:(\d+)m)?", (reason or "").lower())
    if not m or not (m[1] or m[2]):
        return None
    return (datetime.now(timezone.utc) + timedelta(hours=int(m[1] or 0), minutes=int(m[2] or 0))).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def quota_blocked(conn, agent_id: str) -> bool:
    """A real run said the quota is gone until a stated time; a cheap probe succeeding does not outweigh that."""
    r = conn.execute("SELECT json_extract(metadata,'$.quota_resets_at') FROM agents WHERE agent_id=?", (agent_id,)).fetchone()
    return bool(r and r[0] and r[0] > db.now())


def set_status(conn, agent_id: str, status: str, reason: str) -> None:
    assert status in STATUSES, status
    if status == "quota_unavailable" and (until := quota_reset_at(reason)):
        conn.execute("UPDATE agents SET metadata=json_set(metadata, '$.quota_resets_at', ?) WHERE agent_id=?", (until, agent_id))
    row = conn.execute("SELECT status, status_reason FROM agents WHERE agent_id=?", (agent_id,)).fetchone()
    conn.execute("UPDATE agents SET status=?, status_reason=?, status_at=?, healthy=? WHERE agent_id=?",
                 (status, reason[:300], db.now(), int(status == "healthy"), agent_id))
    if row and (row[0], row[1]) != (status, reason[:300]):
        db.record_event(conn, "registry.status", {"from": row[0], "to": status, "reason": reason[:300]},
                        agent_id=agent_id, commit=False)
    conn.commit()


def set_pool_status(conn, agent_id: str, status: str, reason: str) -> list[str]:
    """Quota is the account's, not the variant's: `opencode/*-free` share one allowance. When one `adapter` + `prefix/` model
    reports it exhausted, every healthy sibling of that pool is marked too, so the router stops trying them one by one."""
    row = conn.execute("SELECT adapter, model FROM agents WHERE agent_id=?", (agent_id,)).fetchone()
    set_status(conn, agent_id, status, reason)
    if status != "quota_unavailable" or not row:
        return []
    # ponytail: agy has one account allowance across every variant (no "provider/" prefix), so its pool is the adapter
    like = row[1].split("/")[0] + "/%" if "/" in (row[1] or "") else "%" if row[0] == "agy" else None
    if like is None:
        return []
    sibs = [r[0] for r in conn.execute("SELECT agent_id FROM agents WHERE adapter=? AND model LIKE ? AND status='healthy' AND agent_id!=?",
                                      (row[0], like, agent_id))]
    for s in sibs:
        set_status(conn, s, status, f"pool of {agent_id}: {reason}")
    return sibs


def discover(conn, which=shutil.which, run=subprocess.run, env=os.environ, codex_cache: Path = CODEX_CACHE) -> list[dict]:
    """Reconcile the registry with what is installed. Candidates are never routable until an execution probe confirms
    them; identities are never deleted, a vanished runtime is `not_installed`."""
    t = db.now()
    found = observe(which, run, env, codex_cache)
    for a in found:
        prev = conn.execute("SELECT status, status_reason FROM agents WHERE agent_id=?", (a["agent_id"],)).fetchone()
        conn.execute(
            """INSERT INTO agents(agent_id, adapter, display_name, provider, model, source, version, capabilities,
                                  enforces, healthy, status, status_reason, status_at, last_seen, metadata, created_at)
               VALUES (?,?,?,?,?,?,?,?,?,0,'unhealthy',?,?,?,?,?)
               ON CONFLICT(agent_id) DO UPDATE SET version=excluded.version, source=excluded.source,
                 enforces=excluded.enforces, last_seen=excluded.last_seen,
                 metadata=json_patch(agents.metadata, excluded.metadata)""",
            (a["agent_id"], a["adapter"], a["display_name"], a["provider"], a["model"], a["source"], a["version"],
             db.dumps(CAPABILITIES), db.dumps(a["enforces"]), UNVERIFIED, t, t, db.dumps(a["metadata"]), t),
        )
        # reinstalled, or a variant discovery itself withdrew (a transient listing failure) is offered again: re-prove it.
        # An `unsupported` verdict that came from a probe stays until the runtime changes its answer elsewhere.
        if prev and (prev[0] == "not_installed" or (prev[0] == "unsupported" and (prev[1] or "").endswith(WITHDRAWN))):
            set_status(conn, a["agent_id"], "unhealthy", UNVERIFIED)
    seen = [a["agent_id"] for a in found]
    gone = conn.execute(f"SELECT agent_id, adapter, status FROM agents WHERE agent_id NOT IN "
                        f"({','.join('?' * len(seen))})", seen).fetchall()
    for agent_id, adapter, status in gone:
        if not which(adapter):
            if status != "not_installed":
                set_status(conn, agent_id, "not_installed", f"{adapter} is not installed on this machine")
        elif status != "unsupported":  # the runtime is here but no longer offers this model/role
            set_status(conn, agent_id, "unsupported", f"{adapter} {WITHDRAWN}")
    db.record_event(conn, "registry.discovery", {"observed": seen, "resources": resources()})
    return all_agents(conn)


WITHDRAWN = "no longer offers this variant"
PRUNE_AFTER_DAYS = 14


def prune(conn, days: int = PRUNE_AFTER_DAYS) -> list[str]:
    """Delete agents discovery has not observed for `days` and that no run, champion or replay references.
    Agents with history keep their identity; healthy-but-unused agents are never pruned (they are still being explored)."""
    cutoff = (__import__("datetime").datetime.now(__import__("datetime").timezone.utc)
              - __import__("datetime").timedelta(days=days)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
    gone = [r[0] for r in conn.execute(
        """SELECT agent_id FROM agents a WHERE last_seen < ? AND NOT EXISTS (SELECT 1 FROM runs WHERE agent_id=a.agent_id)
           AND NOT EXISTS (SELECT 1 FROM champions WHERE agent_id=a.agent_id)
           AND NOT EXISTS (SELECT 1 FROM night_replay_queue WHERE agent_id=a.agent_id)""", (cutoff,))]
    for agent_id in gone:
        conn.execute("DELETE FROM agents WHERE agent_id=?", (agent_id,))
    if gone:
        db.record_event(conn, "registry.pruned", {"agents": gone, "unseen_days": days})
    conn.commit()
    return gone


REPROBE_AFTER_H = 24 * 7   # a negative verdict older than this is re-proved: a CLI/provider change must not pin an agent forever
#                          (weekly: daily re-proving of ~75 unsubscribed variants meant a probe session every few minutes)
REPROBE_PER_PASS = 6   # ... a few per pass, so 90 stale variants do not burn quota at once


def needs_probe(conn) -> list[str]:
    """Unverified candidates, temporarily failed agents whose cool-down has passed, and (a few at a time) agents still
    discovered whose negative verdict (unsupported / unhealthy / quota) is older than REPROBE_AFTER_H."""
    from datetime import datetime, timedelta, timezone
    fmt, now = "%Y-%m-%dT%H:%M:%S.%fZ", datetime.now(timezone.utc)
    cutoff, stale = (now - timedelta(minutes=RETRY_AFTER_MIN)).strftime(fmt), (now - timedelta(hours=REPROBE_AFTER_H)).strftime(fmt)
    first = [r[0] for r in conn.execute(
        """SELECT agent_id FROM agents WHERE (status='unhealthy' AND status_reason=?)
           OR (status='temporarily_failed' AND status_at <= ?) ORDER BY agent_id""", (UNVERIFIED, cutoff))]
    old = [r[0] for r in conn.execute(
        """SELECT agent_id FROM agents WHERE status IN ('unsupported','unhealthy','quota_unavailable')
           AND (status_at <= ? OR (status='quota_unavailable' AND status_at < json_extract(metadata,'$.quota_resets_at')))   -- re-probe once a stated quota window passes
           AND last_seen >= ? AND coalesce(json_extract(metadata,'$.quota_resets_at'), '') <= ?
           AND agent_id NOT IN (%s) ORDER BY status_at LIMIT ?""" % ",".join("?" * len(first) or "''"),
        (stale, stale, now.strftime(fmt), *first, REPROBE_PER_PASS))]
    return first + old


def _row(r) -> dict:
    return {**dict(r), "enforces": db.loads(r["enforces"]), "metadata": db.loads(r["metadata"])}


def all_agents(conn) -> list[dict]:
    return [_row(r) for r in conn.execute("SELECT * FROM agents ORDER BY agent_id")]


def healthy_agents(conn) -> list[dict]:
    """The only agents normal routing may ever consider."""
    return [_row(r) for r in conn.execute("SELECT * FROM agents WHERE status='healthy' ORDER BY agent_id")]


def record_probe(conn, agent_id: str, ok: bool, detail: dict) -> None:
    probe = {"ok": ok, "at": db.now(), **detail}
    conn.execute("UPDATE agents SET metadata=json_set(metadata, '$.probe', json(?)) WHERE agent_id=?",
                 (db.dumps(probe), agent_id))
    if ok and quota_blocked(conn, agent_id):
        probe["kept"] = "quota window from a real run has not passed"
    elif ok:
        set_status(conn, agent_id, "healthy", "execution probe succeeded")
    else:
        err = str(detail.get("error") or "probe failed")
        status = classify_failure(err)
        was = conn.execute("SELECT status FROM agents WHERE agent_id=?", (agent_id,)).fetchone()
        if status == "temporarily_failed" and was and was[0] == "temporarily_failed":
            status = "unhealthy"  # failed again after the cool-down: not temporary, so it waits for the slow re-prove
        set_status(conn, agent_id, status, err)
    db.record_event(conn, "registry.probe", probe, agent_id=agent_id)


def resources() -> dict:
    load1, load5, _ = os.getloadavg()
    mem = None
    try:
        mem = int(subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True, text=True, timeout=5).stdout)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        pass
    return {"cpu_count": os.cpu_count(), "load1": round(load1, 2), "load5": round(load5, 2), "ram_bytes": mem}


_INVENTORY: dict = {"at": 0.0, "agy": []}


def model_inventory(codex_cache: Path = CODEX_CACHE, run=subprocess.run, ttl: float = 300.0) -> dict:
    """Read-only inventory of what each CLI offers (not what is routable): codex slugs with context windows, and the
    models `agy models` lists. The agy listing shells out, so it is cached for `ttl` seconds."""
    import time
    if time.time() - _INVENTORY["at"] > ttl:
        _INVENTORY["agy"] = agy_models(run) or _INVENTORY["agy"]
        _INVENTORY["at"] = time.time()
    try:
        codex = [{"slug": m["slug"], "name": m.get("display_name", m["slug"]), "context": m.get("context_window")}
                 for m in json.loads(codex_cache.read_text())["models"]]
    except (OSError, ValueError, KeyError):
        codex = []
    return {"agy": _INVENTORY["agy"], "codex": codex}


_HUMAN = [  # raw provider/probe text -> short human reason, first match wins
    (r"oauth|failed to authenticate|not logged in|login|expired and could not be refreshed", "login expired: sign in again with the CLI (e.g. `claude /login`)"),
    (r"api key.*expired|expired.*api key|invalid api key|api key", "API key expired or invalid: replace it in the provider console"),
    (r"credit|quota|billing|payment required|\b402\b|usage limit|insufficient_quota|subscription|plan (?:does not|doesn't) include", "quota exhausted or plan lacks this model"),
    (r"no longer offers", "model not offered by this CLI any more"),
    (r"not supported|model not found|unknown model|invalid model|does not exist|no such model|requires a newer version|upgrade to the latest|not available (?:for|on)", "model not offered by this CLI or account"),
    (r"timed? ?out|timeout", "probe timed out"),
    (r"rate.?limit|\b429\b|overloaded|\b529\b|\b50[234]\b|model is unavailable|unavailable", "provider temporarily unavailable or rate limited"),
    (r"network|connection", "network error reaching the provider"),
    (r"awaiting an execution probe", "not probed yet"),
]
STALE_PROBE_S = 24 * 3600


def probe_age_s(row: dict) -> float | None:
    from datetime import datetime, timezone
    at = ((row.get("metadata") or {}).get("probe") or {}).get("at") or row.get("status_at")
    try:
        return round((datetime.now(timezone.utc) - datetime.fromisoformat(at.replace("Z", "+00:00"))).total_seconds(), 1)
    except Exception:
        return None


def health(row: dict) -> dict:
    """status + a short human reason (None when healthy), status_at and probe age; the raw text stays in status_reason_raw."""
    import re
    raw, status = row.get("status_reason") or "", row["status"]
    age = probe_age_s(row)
    if status == "healthy":
        reason = "probe stale: last verified over a day ago" if age is not None and age > STALE_PROBE_S else None
    elif status == "not_installed":
        reason = "CLI not installed"
    else:
        reason = next((t for p, t in _HUMAN if re.search(p, raw, re.I)), None) or f"unhealthy: {raw[:120] or 'no error recorded'}"
    return {"status": status, "status_reason": reason, "status_reason_raw": raw or None, "status_at": row.get("status_at"), "probe_age_s": age}


def health_map(conn) -> dict[str, dict]:
    return {a["agent_id"]: health(a) for a in all_agents(conn)}
