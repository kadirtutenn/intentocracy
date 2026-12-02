"""Temporary manager: decompose a complex intent into a small DAG of atomic tasks, run independent ones in parallel.

The planner is judged only on the plan it produced (structure), never on executors' failures. Model-proposed
acceptance commands run on the host, so only single invocations of known test runners are accepted."""
import re
import shlex

from . import db, mandate as mandates, ollaya, priors, verify, workflows
from .classify import max_risk, rule_risk

MAX_TASKS = 8
MAX_DEPTH = 1
MIN_INTELLIGENCE = 0.85   # AA intelligence, min-max normalised over known models; config `orchestrator.min_intelligence`
SAFE_CHECK = re.compile(r"^(?:python3? -m pytest|uv run pytest|pytest|npm test|npm run test|swift build|swift test|"
                        r"cargo test|go test|grep -q|test -[fde])(?:\s+[\w./:=@,+-]+)*$")
PLAN_FIELDS = ["TASKS"]
DESCRIPTION_KEYS = ["description", "objective", "task", "title", "summary"]
CHECK_KEYS = ["check", "acceptance_check", "acceptance", "verify", "test"]
INSTRUCTIONS_KEYS = ["instructions", "instruction", "steps", "details"]


BUILD_ONLY = re.compile(r"^(?:swift build|cargo build|go build|npm run build|tsc)\b")
ROLES = ("helper", "wiring", "behavior")


def atoms(cmds) -> set[str]:
    """The Sovereign's own check commands split on `&&`: commands it authored are trusted as subtask checks verbatim."""
    return {a.strip() for c in cmds or () for a in c.split(" && ") if a.strip()}


def safe_check(cmd, trusted=()) -> str | None:
    """A `&&` chain whose every step is a plain known test-runner invocation or verbatim one of the Sovereign's own
    check steps (`atoms`). Anything else a model wrote never runs on the host."""
    if not isinstance(cmd, str) or not cmd.strip():
        return None
    cmd = cmd.strip()
    for a in (x.strip() for x in cmd.split(" && ")):
        if a in trusted:
            continue
        if not a or re.search(r"[;&|`$<>(){}\\\\\n]", a):
            return None
        try:
            shlex.split(a)
        except ValueError:
            return None
        if not SAFE_CHECK.match(a):
            return None
    return cmd


def build_only(cmd: str | None) -> bool:
    return not cmd or all(BUILD_ONLY.match(a.strip()) for a in cmd.split(" && "))


def parse_plan(worker_return: dict | None, trusted=()) -> list[dict] | None:
    """Tasks keyed and dependency-ordered (a DAG); the legacy {description, check} shape is a DAG without edges.
    Unknown or cyclic dependencies make the plan unusable (the planner is judged on its structure)."""
    tasks = (worker_return or {}).get("TASKS")
    if not isinstance(tasks, list) or not tasks:
        return None
    out = []
    for i, t in enumerate(tasks[:MAX_TASKS]):
        if isinstance(t, str):
            t = {"description": t}
        if not isinstance(t, dict):
            return None
        # models vary the key names (measured: objective/deliverable/acceptance_check); accept the common ones
        desc = next((str(t[k]) for k in DESCRIPTION_KEYS if str(t.get(k) or "").strip()), "")
        if t.get("deliverable") and str(t["deliverable"]) not in desc:
            desc = f"{desc} (deliverable: {t['deliverable']})" if desc else str(t["deliverable"])
        if not desc.strip():
            return None
        check = next((t[k] for k in CHECK_KEYS if t.get(k)), None)
        deps, files, symbols, uses = (t.get(k) or [] for k in ("deps", "files", "symbols", "uses"))
        if not all(isinstance(x, list) for x in (deps, files, symbols, uses)):
            return None
        instructions = next((str(t[k]) for k in INSTRUCTIONS_KEYS if str(t.get(k) or "").strip()), "")
        out.append({"key": str(t.get("key") or t.get("id") or f"t{i + 1}"), "description": desc.strip()[:600],
                    "instructions": instructions.strip()[:2000],
                    "deps": [str(d) for d in deps], "files": sorted({str(f).strip().removeprefix("./") for f in files if f}),
                    "bucket": t["bucket"] if t.get("bucket") in ollaya.BUCKETS else None,
                    "size": t["size"] if t.get("size") in ("S", "M") else "M",
                    "symbols": sorted({str(x).strip() for x in symbols if x}), "uses": sorted({str(x).strip() for x in uses if x}),
                    "role": t["role"] if t.get("role") in ROLES else "behavior",
                    "check": safe_check(check, trusted), "proposed_check": check})
    keys = [t["key"] for t in out]
    if len(set(keys)) != len(keys) or any(d not in keys or d == t["key"] for t in out for d in t["deps"]):
        return None
    return topological(out)


def topological(plan: list[dict]) -> list[dict] | None:
    """Plan order kept where the edges allow it; None on a cycle."""
    done, out, left = set(), [], list(plan)
    while left:
        nxt = next((t for t in left if set(t["deps"]) <= done), None)
        if nxt is None:
            return None
        done.add(nxt["key"])
        out.append(nxt)
        left.remove(nxt)
    return out


def _ancestors(plan: list[dict]) -> dict[str, set]:
    out = {}
    for t in plan:   # topological order: every dependency's ancestors are already known
        out[t["key"]] = set(t["deps"]).union(*(out[d] for d in t["deps"])) if t["deps"] else set()
    return out


def validate(plan: list[dict], min_tasks: int = 2) -> list[str]:
    """Deterministic plan rules (ADR-020): a split that can collide is a planning error, rejected before anything runs.
    Two tasks may run at the same time only if neither depends on the other; such tasks must own disjoint files and
    disjoint symbols, a task using another task's symbol must depend on it, and every task is small and checkable."""
    errs, anc = [], _ancestors(plan)
    if len(plan) < min_tasks:   # a resumed plan may legitimately have one task left
        errs.append("a single-task plan is not a decomposition: split the work into at least two small tasks")
    owner = {}
    for t in plan:
        k = t["key"]
        files = t.get("files")
        if not isinstance(files, list) or not files:
            errs.append(f"task {k}: missing files")
        if not (isinstance(t.get("files"), list) and t.get("files")):
            errs.append(f"{k} declares no files: list every path it creates or modifies")
        if t["size"] != "S":
            errs.append(f"{k} is size M: split it into S tasks (one small change, one check each)")
        if not isinstance(t.get("instructions"), str) or not str(t.get("instructions")).strip():
            errs.append(f"task {k}: missing instructions")
        if t["proposed_check"] and not t["check"]:
            errs.append(f"{k}: check {str(t['proposed_check'])[:120]!r} is not allowed; use a plain test-runner command "
                        "or verbatim one of the Sovereign's check steps (joined with ' && ')")
        elif t["role"] == "behavior" and build_only(t["check"]):
            errs.append(f"{k} changes behaviour but its check only builds: give it a check that exercises that behaviour")
        for sym in t["symbols"]:
            owner.setdefault(sym, []).append(k)
    related = lambda a, b: a in anc[b] or b in anc[a]
    for i, a in enumerate(plan):
        for b in plan[i + 1:]:
            if related(a["key"], b["key"]):
                continue
            if (both := set(a.get("files") or []) & set(b.get("files") or [])):
                errs.append(f"{a['key']} and {b['key']} can run at the same time but both touch {sorted(both)}: give each "
                            "file one owner, put shared code in its own task and make the others depend on it")
            if (both := set(a["symbols"]) & set(b["symbols"])):
                errs.append(f"{a['key']} and {b['key']} both define {sorted(both)}: every symbol has exactly one owner")
    for t in plan:
        for sym in t["uses"]:
            for o in owner.get(sym, []):
                if o != t["key"] and o not in anc[t["key"]]:
                    errs.append(f"{t['key']} uses {sym} defined by {o} but does not depend on it")
    return errs


def scoped_text(t: dict) -> str:
    """The subtask's instruction with the files it owns: sibling tasks run at the same time on other branches."""
    parts = []
    if t.get("description"):
        parts.append(str(t["description"]))
    if t.get("instructions"):
        parts.append(str(t["instructions"]))
    files = t.get("files") or []
    if files:
        parts.append(f"Create or modify ONLY these files: {', '.join(files)}. Other tasks are changing "
                     "other files of this project at the same time; touching any other file makes this task fail.")
    return "\n\n".join(parts)


def scope_violation(changed: list[str], files: list[str]) -> list[str]:
    """Paths a subtask changed beyond the files its plan task owns (checked after it ran: agents do not always obey)."""
    return sorted(set(changed) - set(files))


def ready(plan: list[dict], merged: set, running: list[dict], started: set) -> list[dict]:
    """Not started, every dependency integrated, and no file shared with a running task (or one picked this round).
    A task that declares no files may touch anything: it runs alone (the legacy plan shape therefore runs in order)."""
    if any(not t["files"] for t in running):
        return []
    busy, out = {f for t in running for f in t["files"]}, []
    for t in plan:
        if t["key"] in started or not set(t["deps"]) <= merged:
            continue
        if not t["files"]:
            if not running and not out:
                return [t]
            continue
        if busy & set(t["files"]):
            continue
        out.append(t)
        busy |= set(t["files"])
    return out


def fingerprint(t: dict, text: str, write: bool, parent_risk: str) -> dict | None:
    """The planner's bucket/size replace classification for a subtask. Risk never drops below the parent intent's (a
    part of a medium-risk change is not low-risk work that may self-accept) or the deterministic risk rules."""
    if not t.get("bucket"):
        return None
    return {"bucket": t["bucket"], "risk": max_risk(rule_risk(text), parent_risk), "complexity": 1 if t["size"] == "S" else 3,
            "mutates": write, "needs_repository": True, "degraded": False, "sources": {"all": "planner"},
            "confidence": {}}


MULTI_PART = re.compile(r"(?m)^\s*(?:\d+[.)]|[-*•]|\(\d+\))\s+\S|\(\d+\)\s*\S")
LONG_INTENT = 900


def multi_part(text: str) -> str | None:
    """Plan up front when the request names 3+ deliverables or is long: weak executors do narrow, specific subtasks
    better than one sprawling brief. Text shape only; the classifier's complexity is not a size signal (ADR-013)."""
    if len(MULTI_PART.findall(text)) >= 3:
        return "request lists 3+ separate deliverables"
    if len(text) > LONG_INTENT:
        return f"request is long ({len(text)} chars)"
    return None


def too_big(conn, text: str, project_id: str) -> str | None:
    """Decompose up front instead of paying a whole timeout first: a similar intent in this project already ran out
    of our time budget (`retry.decompose`). The classifier's complexity is not a size signal (ADR-013, AUC 0.485)."""
    for prev, rid in conn.execute("""SELECT i.raw_request, json_extract(e.payload,'$.from_run') FROM events e
                                     JOIN intents i ON i.intent_id=e.intent_id WHERE e.kind='retry.decompose'
                                     AND i.project_id=? ORDER BY e.ts DESC LIMIT 50""", (project_id,)):
        if workflows._similarity(conn, text, prev, None) >= workflows.MIN_SIMILARITY:
            return f"a similar intent timed out ({rid})"
    return None


def orchestrators(conn, planners: list[dict]) -> tuple[list[dict], str]:
    """The planner decides every subtask's shape, so it is held to an intelligence floor and is NOT subject to the
    Sovereign's operator exclusions (a free-only policy steers executors, never the orchestrator; ADR-018).
    Agents without an AA score are dropped while any scored agent clears the floor; none clears it -> all planners."""
    floor = db.get_config(conn, "orchestrator.min_intelligence", MIN_INTELLIGENCE)
    data = priors.load()
    smart = [a for a in planners if (priors.score(a["agent_id"], "planning", data) or 0) >= floor]
    return (smart, f"intelligence >= {floor}") if smart else (planners, f"no planner clears intelligence {floor}")


def planner_mandate(base: dict, trusted=(), rejected: list[str] | None = None) -> dict:
    m = dict(base)
    m["constraints"] = base["constraints"] + [
        "Do not modify any files: only plan",
        f"Decompose into 2..{MAX_TASKS} small tasks; each is size S (one small change a cheap agent finishes in a few "
        "minutes), with one objective, one deliverable and one acceptance check",
        "Tasks without a dependency between them run AT THE SAME TIME on separate branches that are merged afterwards, so "
        "they must never collide: every file and every symbol (function, type) has exactly one owner task. Put shared "
        "code (helpers, types) in its own task first; tasks using it list it in `deps` and the symbols in `uses`",
        "Prefer one file per task: where the language allows several files per module (Swift, Go, Python packages), split "
        "a large new file into a helper file plus one file per feature instead of giving one task the whole file",
        "Files every change tends to touch (package manifests, lock files, registries, __init__/index files, one-line "
        "wiring into an existing runner) belong to ONE task, normally the last one, depending on the tasks it wires in",
        "`role`: helper (shared code only), wiring (connects finished parts), or behavior (anything users or tests can "
        "observe). A behavior task's check must exercise that behaviour, not only build",
        "A check is a plain test-runner command (`python3 -m pytest -q tests/test_x.py`, `swift test --filter X`) or "
        "verbatim one or more of these Sovereign check steps joined with ' && ': " + (" | ".join(sorted(trusted)) or "(none)"),
        "Never add a verification-only or review-only task: every task changes files; the integrated result is verified "
        "with the Sovereign's checks automatically",
        f"`bucket` is one of {sorted(ollaya.BUCKETS)}",
        "Every task must set `files`: a non-empty list of repo-relative paths it creates or modifies",
        "Every task must set `instructions`: 3-8 sentences describing exactly what to do in those files",
        "Every task's `check` must be a plain test-runner command allowed by SAFE_CHECK and must not be build-only for a behavior task",
        'TASKS must be a JSON list of objects exactly like {"key": "t1", "description": "...", "deps": [], '
        '"bucket": "code_small_edit", "size": "S", "role": "helper", "files": ["path/a.py"], '
        '"instructions": "3-8 sentences describing the exact change", "symbols": ["helper_fn"], '
        '"uses": [], "check": "..."}']
    if rejected:
        m["constraints"].append("Your previous plan was rejected by deterministic plan rules; fix every point: "
                                + "; ".join(rejected[:12]))
    m["return_contract"] = {**base["return_contract"], "fields": mandates.RETURN_FIELDS + PLAN_FIELDS}
    return m


def judge_plan(conn, run_id: str, plan: list[dict] | None, worker_return, errors=()) -> None:
    ok = plan is not None and not errors
    verify.record_evaluation(conn, run_id, "deterministic", ok,
                             evidence={"tasks": len(plan or []), "unsafe_checks_dropped":
                                       sum(1 for t in plan or [] if t["proposed_check"] and not t["check"]),
                                       **({"rule_violations": list(errors)} if errors else {})},
                             failure_type=None if ok else "DECOMPOSITION", counts_for_merit=True,
                             evaluator_id="plan-structure")
    conn.execute("UPDATE runs SET accepted=?, verified=1, failure_type=?, acceptance_source='plan_structure' WHERE run_id=?",
                 (int(ok), None if ok else "DECOMPOSITION", run_id))
    conn.commit()
