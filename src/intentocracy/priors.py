"""External benchmark priors (Artificial Analysis): the starting guess for every agent, refreshed weekly.

epistemic='external': never verified by this system. Unknown stays null (never 0). The seed ships in the package;
the live copy lives under the Intentocracy home so refreshes never modify the package. Every registered agent's model
is mapped to an AA slug automatically (`slug_for`); the /models listing gives most models in one request, model pages
fill the rest. Verified evidence outweighs the prior after a handful of runs: Beta strength STRENGTH, p in P_LO..P_HI.
"""
import json
import re
import threading
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path

from . import db
from .config import load_settings

SOURCE = "https://artificialanalysis.ai/models"
SEED = Path(__file__).with_name("benchmark_priors.json")
REFRESH_EVERY = timedelta(days=7)
FETCH_TIMEOUT_S = 10
TOTAL_BUDGET_S = 120
STRENGTH = 6.0
P_LO, P_HI = 0.3, 0.8
UA = ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) "
      "Chrome/124.0 Safari/537.36")
TERMINAL_BUCKETS = ("code_repo_change", "code_small_edit", "debugging", "testing", "devops")
BUCKETS = ("architecture", "code_repo_change", "code_review", "code_small_edit", "debugging", "devops", "extraction",
           "implementation", "other", "planning", "research", "testing", "verification", "writing", "data_analysis")
METRICS = ("intelligence_index", "terminal_bench_40", "cost_per_task", "output_speed", "time_per_task")
_KEYS = {"intelligence_index": ("intelligenceIndex",), "terminal_bench_40": ("terminalBench40",),
         "cost_per_task": ("intelligenceIndexCostPerTask", "costPerTask"),
         "output_speed": ("medianOutputSpeed",), "time_per_task": ("intelligenceIndexTimePerTask",)}
CLAUDE_ALIASES = {"opus": "claude-opus-5-5", "sonnet": "claude-sonnet-5-5", "haiku": "claude-haiku-5-5",
                  "fable": "claude-fable-5-1"}   # the claude CLI's short names follow the newest model of each line
_LOCK = threading.Lock()


def bucket_metric(bucket: str) -> str:
    return "terminal_bench_40" if bucket in TERMINAL_BUCKETS else "intelligence_index"


def path() -> Path:
    return load_settings().home / "benchmark_priors.json"


def load() -> dict:
    for p in (path(), SEED):
        try:
            return json.loads(p.read_text())
        except (OSError, ValueError):
            continue
    return {"source": SOURCE, "attempted_at": None, "fetched_at": None, "models": {}}


def _save(data: dict) -> None:
    p = path()
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=2))
    tmp.replace(p)


def slug_for(model: str) -> str | None:
    """Runtime model name -> AA slug guess: 'opencode/deepseek-v4.1-flash-free' -> 'deepseek-v4-1-flash',
    'gemini-3.8-flash-high' -> 'gemini-3-8-flash'. A wrong guess just finds no page (stays unknown)."""
    m = model.rsplit("/", 1)[-1].lower()
    if m in CLAUDE_ALIASES:
        return CLAUDE_ALIASES[m]
    if m == "default":
        return None
    m = re.sub(r"-(free|preview|thinking|contributor)$", "", m)
    m = re.sub(r"-(low|medium|high)$", "", m)   # effort suffixes only: "-max" is part of names like qwen3.8-max
    m = re.sub(r"-(free|preview|thinking|contributor)$", "", m)
    return m.replace(".", "-") or None


def alias_for(agent_id: str, models: dict | None = None) -> str | None:
    """Agent id 'runtime:role@model' -> alias key: the model itself, its effort-free base, or its AA slug."""
    models = load()["models"] if models is None else models
    model = agent_id.split("@", 1)[1] if "@" in agent_id else agent_id
    for cand in (model, re.sub(r"-(low|medium|high)$", "", model), slug_for(model)):
        if cand and cand in models:
            return cand
    return None


def scores(models: dict | None = None) -> dict[str, dict[str, float | None]]:
    """alias -> metric -> min-max normalised 0..1 across models with a known value (null if <2 distinct values)."""
    models = load()["models"] if models is None else models
    out: dict[str, dict] = {a: {} for a in models}
    for m in ("intelligence_index", "terminal_bench_40", "output_speed"):
        known = {a: v[m] for a, v in models.items() if isinstance(v.get(m), (int, float))}
        lo, hi = min(known.values(), default=0), max(known.values(), default=0)
        for a in models:
            out[a][m] = (known[a] - lo) / (hi - lo) if a in known and hi > lo else None
    return out


def score(agent_id: str, bucket: str, data: dict | None = None) -> float | None:
    models = (data or load())["models"]
    alias = alias_for(agent_id, models)
    return None if alias is None else scores(models)[alias][bucket_metric(bucket)]


def speed(agent_id: str, data: dict | None = None) -> float | None:
    """AA median output speed, min-max normalised 0..1 across known models (None = unknown)."""
    models = (data or load())["models"]
    alias = alias_for(agent_id, models)
    return None if alias is None else scores(models)[alias]["output_speed"]


def beta_for(score_: float) -> tuple[float, float]:
    p = P_LO + (P_HI - P_LO) * min(1.0, max(0.0, score_))
    return STRENGTH * p, STRENGTH * (1 - p)


def parse_page(html: str) -> dict:
    """Metrics of the FIRST model object in the page's backslash-escaped embedded JSON (absent -> None)."""
    text = html.replace('\\"', '"').replace("\\\\", "\\")
    out = dict.fromkeys(METRICS)
    first = min((m.start() for ks in _KEYS.values() for k in ks
                 if (m := re.search(rf'"{k}"\s*:', text))), default=None)
    if first is None:
        return out
    depth, start = 0, 0
    for i in range(first, -1, -1):  # innermost enclosing object
        c = text[i]
        depth += (c == "}") - (c == "{")
        if depth < 0:
            start = i
            break
    depth, end = 0, len(text)
    for i in range(start, len(text)):
        depth += (text[i] == "{") - (text[i] == "}")
        if depth == 0:
            end = i + 1
            break
    obj = text[start:end]
    for metric, ks in _KEYS.items():
        for k in ks:
            if m := re.search(rf'"{k}"\s*:\s*(-?\d+(?:\.\d+)?)', obj):
                out[metric] = float(m.group(1))
                break
    return out


def parse_list(html: str) -> dict[str, dict]:
    """The /models listing: slug -> metrics for every full model record embedded in the page."""
    text = html.replace('\\"', '"').replace("\\\\", "\\")
    out = {}
    for anchor in re.finditer(r'"intelligenceIndexIsEstimated"', text):
        depth, start = 0, None
        for i in range(anchor.start(), -1, -1):
            depth += (text[i] == "}") - (text[i] == "{")
            if depth < 0:
                start = i
                break
        if start is None or not (sm := re.match(r'\{"id":"[^"]*","slug":"([^"]+)"', text[start:start + 200])):
            continue
        out.setdefault(sm.group(1), parse_page(text[start:start + 40000]))
    return out


def fetch_list() -> dict[str, dict]:
    req = urllib.request.Request(SOURCE, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=FETCH_TIMEOUT_S * 3) as r:  # noqa: S310 - fixed https host
        return parse_list(r.read().decode("utf-8", "replace"))


def fetch(slug: str) -> dict:
    req = urllib.request.Request(f"{SOURCE}/{slug}", headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=FETCH_TIMEOUT_S) as r:  # noqa: S310 - fixed https host
        return parse_page(r.read().decode("utf-8", "replace"))


def due(data: dict, now: datetime | None = None) -> bool:
    last = data.get("attempted_at")
    if not last:
        return True
    try:
        t = datetime.fromisoformat(last.replace("Z", "+00:00"))
    except ValueError:
        return True
    return (now or datetime.now(timezone.utc)) - t >= REFRESH_EVERY


def next_refresh_at(data: dict) -> str | None:
    last = data.get("attempted_at")
    if not last:
        return None
    t = datetime.fromisoformat(last.replace("Z", "+00:00")) + REFRESH_EVERY
    return t.strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def refresh(fetcher=fetch, monotonic=None, *, agents=(), lister=None) -> dict:
    """Per-slug failures keep the previous values; an empty parse never overwrites known numbers with null.
    `agents`: registered agent ids; each one's model gets an entry (slug guessed by `slug_for`) so new runtimes and
    free models are scored without a hand-written mapping. `lister`: the one-request /models listing."""
    import time
    clock = monotonic or time.monotonic
    with _LOCK:
        data = load()
        models = data["models"]
        try:
            seed = json.loads(SEED.read_text())["models"]
        except (OSError, ValueError):
            seed = {}
        for alias in [a for a, m in models.items() if not m.get("slug") and a not in seed]:
            del models[alias]   # legacy "no slug" placeholders would block the automatic slug guess below
        for alias, m in seed.items():   # the package's slug mapping is authoritative; a changed slug drops stale numbers
            if alias in models and models[alias].get("slug") != m.get("slug"):
                models[alias] = {"slug": m.get("slug")}
            models.setdefault(alias, {"slug": m.get("slug")})
        for agent_id in agents:
            if alias_for(agent_id, models) is None and (sl := slug_for(agent_id.split("@", 1)[-1])):
                models[sl] = {"slug": sl}
        t0, errors, updated = clock(), {}, 0
        listing: dict = {}
        if lister:
            try:
                listing = lister()
            except Exception as e:  # noqa: BLE001 - per-model pages are still tried
                errors["_listing"] = f"{type(e).__name__}: {e}"
        for alias, m in models.items():
            if not m.get("slug"):
                continue
            if m["slug"] not in listing and clock() - t0 > TOTAL_BUDGET_S:
                errors[alias] = "budget exhausted"
                continue
            try:
                got = listing.get(m["slug"]) or fetcher(m["slug"])
            except Exception as e:  # noqa: BLE001 - one dead page must not lose the others
                errors[alias] = f"{type(e).__name__}: {e}"
                continue
            if not any(v is not None for v in got.values()):
                errors[alias] = "no metrics found in page"
                continue
            for k, v in got.items():
                if v is not None:
                    m[k] = v
            m.update(source=f"{SOURCE}/{m['slug']}", fetched_at=db.now(), epistemic="external")
            updated += 1
        data["attempted_at"] = db.now()
        if updated:
            data["fetched_at"] = data["attempted_at"]
        _save(data)
    return {"updated": updated, "errors": errors}


def view(agents: list[dict]) -> dict:
    """The GET /priors contract."""
    data = load()
    models = data["models"]
    sc = scores(models)
    return {
        "source": SOURCE, "fetched_at": data.get("fetched_at"), "next_refresh_at": next_refresh_at(data),
        "bucket_metric": {b: bucket_metric(b) for b in BUCKETS},
        "models": [{"alias": a, "slug": m.get("slug"), "intelligence_index": m.get("intelligence_index"),
                    "terminal_bench_40": m.get("terminal_bench_40"), "cost_per_task": m.get("cost_per_task"),
                    "output_speed": m.get("output_speed"), "time_per_task": m.get("time_per_task"),
                    "fetched_at": m.get("fetched_at")} for a, m in models.items()],
        "agents": [{"agent_id": ag["agent_id"], "alias": (al := alias_for(ag["agent_id"], models)),
                    "family": ag["agent_id"].split(":", 1)[0],
                    "bucket_scores": {b: (sc[al][bucket_metric(b)] if al else None) for b in BUCKETS}}
                   for ag in agents],
    }


def loop(plane) -> None:
    """Daemon thread: at most one refresh per week, never while paused; checked hourly."""
    delay = 30  # first check shortly after start, then hourly
    while not plane.stopping.wait(delay):
        delay = 3600
        if plane.paused.is_set() or not due(load()):
            continue
        try:
            conn = plane.conn()
            from . import registry
            res = refresh(agents=[a["agent_id"] for a in registry.all_agents(conn)], lister=fetch_list)
            db.record_event(conn, "priors.refresh", res)
            conn.close()
        except Exception:  # noqa: BLE001 - priors must never take the plane down
            pass
