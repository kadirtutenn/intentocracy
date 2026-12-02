import hashlib
import subprocess

from intentocracy import db


def git_repo(path):
    path.mkdir(parents=True, exist_ok=True)
    run = lambda *a: subprocess.run(["git", *a], cwd=path, capture_output=True, check=True)
    run("init", "-q")
    (path / "app.py").write_text("print('hi')\n")
    run("add", "-A")
    run("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init")
    return path


def agent(conn, agent_id, enforces=("read", "write"), unfiltered=0):
    t = db.now()
    conn.execute("""INSERT INTO agents(agent_id, adapter, display_name, enforces, unfiltered, healthy, status, status_reason,
                                       last_seen, created_at) VALUES (?,?,?,?,?,1,'healthy','test',?,?)""",
                 (agent_id, agent_id.split(":")[0], agent_id, db.dumps(list(enforces)), unfiltered, t, t))
    conn.commit()
    return {"agent_id": agent_id, "enforces": list(enforces), "unfiltered": unfiltered}


def task(conn, bucket="research", task_id=None):
    t = db.now()
    iid, mid, tid = db.new_id("int"), db.new_id("mis"), task_id or db.new_id("tsk")
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)",
                 (iid, "x", "x", "low", t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)",
                 (mid, iid, "NEW", t, t))
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)",
                 (tid, mid, bucket, "x", t))
    conn.commit()
    return mid, tid


def verified_run(conn, agent_id, bucket, passed, cost=None, counts=1, failure_type=None):
    mid, tid = task(conn, bucket)
    rid = db.new_id("run")
    t = db.now()
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, verified, cost)
                    VALUES (?,?,?,?,?,?,?,?,1,?)""",
                 (rid, mid, tid, agent_id, t, t, "done", int(passed), db.dumps(cost or {})))
    conn.execute("""INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, failure_type, counts_for_merit, created_at)
                    VALUES (?,?,?,?,?,?,?)""",
                 (db.new_id("evl"), rid, "deterministic", int(passed), failure_type, counts, t))
    conn.commit()
    return rid


class ScriptedOllaya:
    """Offline stand-in for the decision client. `script(state, questions) -> {question: raw answer}`; counts calls.
    Raw answers use the real wire shape: {"type": "noul", "noul": 0.9} / {"type": "choice", "choice": x, "probabilities": {...}}."""
    model = "scripted"

    def __init__(self, script=None, latency=5):
        self.script, self.calls, self.latency = script or (lambda s, q: {}), [], latency

    def runtime(self):
        """What this stand-in 'is' for result caching: its script's code and captured values. Two judges that answer
        differently must never share cached eval results just because both are called 'scripted'."""
        c = getattr(self.script, "__code__", None)
        cells = [x.cell_contents for x in (getattr(self.script, "__closure__", None) or ())]
        return {"scripted": hashlib.sha256(repr((c and (c.co_code, c.co_consts, c.co_names), cells)).encode()).hexdigest()[:12]}

    def decide_full(self, state, questions):
        self.calls.append((state, questions))
        return self.script(state, questions), self.latency, {"state_truncated": False, "input_tokens": 10}

    def decide(self, state, questions):
        a, lat, _ = self.decide_full(state, questions)
        return a, lat


def noul_ans(p):
    return {"type": "noul", "noul": p}


def choice_ans(label, probs=None):
    probs = probs or {label: 0.9}
    return {"type": "choice", "choice": label, "confidence": probs.get(label, 0.9), "probabilities": probs}


def score_ans(level, n=4, conf=0.8):
    probs = {str(i): (conf if i == level else (1 - conf) / (n - 1)) for i in range(n)}
    return {"type": "score", "score": float(level), "confidence": conf, "probabilities": probs}
