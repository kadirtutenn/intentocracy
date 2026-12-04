"""Human surface. Mutations go through the control plane (daemon); `--offline` is explicit recovery mode.
Read-only commands read the authoritative SQLite state directly."""
import argparse
import json
import sys

from . import __version__, db, memory, orchestrator, registry, router, verify
from .config import load_settings
from .ollaya import OllayaClient


def _conn(s):
    return db.connect(s.db_path)


def _print(obj, as_json: bool = False):
    if as_json or not isinstance(obj, dict):
        print(json.dumps(obj, indent=2, ensure_ascii=False, default=str))
        return
    for k, v in obj.items():
        if v not in (None, "", [], {}) and k != "fingerprint":
            print(f"{k:>12}: {v}")


class NoPlane(Exception):
    pass


def _plane(args, s):
    """Returns a daemon client, or None when the caller explicitly chose --offline."""
    from .daemon import Client
    if getattr(args, "offline", False):
        return None
    c = Client(s)
    if c.available():
        return c
    raise NoPlane("control plane not running: start it with `intentocracy daemon run` "
                  "(or `daemon install`), or pass --offline for direct recovery-mode access")


def warn_weak(checks):
    """Warns on stderr about each --verify check that cannot fail: it proves nothing about the change."""
    for c in verify.weak_checks(checks or []):
        print(f"warning: check cannot fail and proves nothing: {c}", file=sys.stderr)


def _print_agents(rows):
    for r in rows:
        probe = (r["metadata"] or {}).get("probe") or {}
        flag = "ok " if r["healthy"] else "-- "
        note = "" if not probe else (" probe ok" if probe.get("ok") else f" probe failed: {str(probe.get('error'))[:90]}")
        print(f"{flag}{r['agent_id']:<42} {r['version'] or '':<26} enforces={','.join(r['enforces']) or 'none'}{note}")


def cmd_discover(args, s):
    c = _plane(args, s)
    if c:
        agents = None
        if args.only:
            agents = [a["agent_id"] for a in c.get("/agents") if args.only in a["agent_id"]]
        _print_agents(c.post("/discover", {"probe": args.probe, "agents": agents}, timeout=900))
        return
    conn = _conn(s)
    rows = registry.discover(conn)
    if args.probe:
        orchestrator.probe(conn, [r["agent_id"] for r in rows if not args.only or args.only in r["agent_id"]])
        rows = registry.all_agents(conn)
    _print_agents(rows)


def cmd_run(args, s):
    from pathlib import Path
    warn_weak(args.verify)
    body = {"text": args.intent, "project": str(Path(args.project).expanduser().resolve()),
            "allow_write": args.allow_write, "read_only": args.read_only, "approve": args.approve,
            "verify": args.verify, "re_target": args.re_target, "re_basis": args.re_basis, "re_purpose": args.re_purpose,
            "frontier": args.frontier, "decompose": args.decompose, "title": args.title, "summary": args.summary}
    c = _plane(args, s)
    if c:
        out = c.post("/intents", {**body, "wait": True}, timeout=s.run_timeout_s + 600)
    else:
        conn = _conn(s)
        if not registry.all_agents(conn):
            registry.discover(conn)
        out = orchestrator.run_intent(conn, s, args.intent, body["project"], allow_write=args.allow_write,
                                      read_only=args.read_only, approve=args.approve, verify_cmds=args.verify,
                                      re_target=args.re_target, re_basis=args.re_basis, re_purpose=args.re_purpose,
                                      frontier=args.frontier, decompose=args.decompose,
                                      title=args.title, summary=args.summary,
                                      ollaya=OllayaClient(s.ollaya_url, s.ollaya_model),
                                      embedder=memory.embedder_from(s)).to_dict()
    _print(out, args.json)
    return 0 if out.get("state") in ("ARCHIVED", "VERIFYING") else 1


def cmd_verdict(args, s):
    accepted = args.cmd == "accept"
    ft = getattr(args, "failure_type", "MODEL")
    c = _plane(args, s)
    if c:
        state = c.post(f"/runs/{args.run_id}/verdict", {"accepted": accepted, "reason": args.reason or "",
                                                        "failure_type": ft})["mission_state"]
    else:
        state = orchestrator.human_verdict(_conn(s), args.run_id, accepted, args.reason or "", ft)
    print(f"{args.run_id}: {args.cmd}ed; mission {state}")


def cmd_grant(args, s):
    c = _plane(args, s)
    out = c.post(f"/missions/{args.mission_id}/grant",
                 {"approve": args.approve, "allow_write": args.allow_write, "read_only": args.read_only,
                  "verify": args.verify})
    print(f"{args.mission_id}: superseded; new job {out['job_id']}")


def cmd_cancel(args, s):
    print(_plane(args, s).post(f"/missions/{args.ref}/cancel" if not args.ref.startswith("job_")
                               else f"/jobs/{args.ref}/cancel"))


def cmd_pause(args, s):
    print(_plane(args, s).post(f"/{args.cmd}"))


def cmd_why(args, s):
    print(orchestrator.explain(_conn(s), args.ref))


def cmd_status(args, s):
    from .daemon import Client
    conn = _conn(s)
    c = Client(s)
    o = OllayaClient(s.ollaya_url, s.ollaya_model)
    agents = registry.all_agents(conn)
    plane = c.get("/health") if c.available() else None
    print(f"plane      {'running' if plane else 'not running'}"
          + (f" (queue {plane['queue']}, paused {plane['paused']}, active {plane['active_job']})" if plane else ""))
    print(f"state      {s.db_path} (schema v{conn.execute('PRAGMA user_version').fetchone()[0]})")
    print(f"ollaya     {'healthy' if o.health() else 'UNAVAILABLE (deterministic fallback)'} {s.ollaya_url}")
    print(f"agents     {sum(a['healthy'] for a in agents)} healthy / {len(agents)} known")
    for r in conn.execute("SELECT state, count(*) n FROM missions GROUP BY state"):
        print(f"missions   {r['state']}: {r['n']}")
    for r in conn.execute("""SELECT r.run_id, r.agent_id, r.status, r.accepted, t.bucket FROM runs r
                             JOIN tasks t ON t.task_id=r.task_id ORDER BY r.started_at DESC LIMIT ?""", (args.limit,)):
        print(f"run        {r['run_id']} {r['bucket']:<16} {r['agent_id']:<40} {r['status']} accepted={r['accepted']}")


def cmd_leaderboard(args, s):
    rows = router.leaderboard(_conn(s), args.bucket)
    if args.json:
        print(json.dumps(rows, indent=2))
        return
    for r in rows:
        print(f"{r['bucket']:<16} {r['agent_id']:<42} p={r['p_accept']:<6} n={r['verified_samples']:<3} "
              f"runs={r['runs']:<3} accepted={r['accepted']:<3} wall={r['mean_wall_s']}s tokens={r['mean_tokens']}")


def cmd_memory(args, s):
    if args.action == "reindex":
        c = _plane(args, s)
        print(c.post("/memory/reindex", timeout=900) if c else {"reindexed": memory.reindex(_conn(s), memory.embedder_from(s))})
        return
    conn = _conn(s)
    if args.action == "health":
        _print(memory.health(conn, memory.embedder_from(s)))
        return
    hits = memory.search(conn, args.query or "", embedder=memory.embedder_from(s), k=args.k)
    for h in hits:
        print(f"{h['score']:.4f} [{h['entity_type']}] ({'+'.join(h['sources'])}) {h['text'][:160]}")
    for d in hits.degraded:
        print(f"degraded: {d}")


def cmd_skills(args, s):
    from . import skills
    conn = _conn(s)
    if args.action == "discover":
        if not args.offline and _plane(args, s):
            print("the control plane re-indexes skills on start and every 15 minutes; use --offline to force now")
            return
        print(skills.discover_skills(conn, embedder=memory.embedder_from(s)), f"tools: {skills.discover_tools(conn)}")
        return
    if args.action == "select":
        for c in skills.select_skills(conn, args.query or "", embedder=memory.embedder_from(s),
                                      ollaya=OllayaClient(s.ollaya_url, s.ollaya_model)):
            print(f"{c['name']:<32} relevance={c.get('relevance')} lift={c['skill_lift']} {c['path']}")
        return
    n = conn.execute("SELECT count(*), sum(healthy) FROM skills").fetchone()
    print(f"skills: {n[1] or 0} healthy / {n[0]} indexed")
    for r in conn.execute("SELECT source, count(*) FROM skills WHERE healthy=1 GROUP BY source"):
        print(f"  {r[0]:<16} {r[1]}")


def cmd_calibration(args, s):
    from . import classify
    for c in classify.calibration(_conn(s)):
        print(f"{c['contract']:<16} {c['question']:<10} n={c['n']:<4} accuracy={c['accuracy']} bands={c['bands']}")


def cmd_ledger(args, s):
    """Cost per accepted outcome, reconciled against the runs underneath (exit 1 when an invariant fails)."""
    from . import metrics
    c, since = _conn(s), args.since
    r = metrics.reconcile(c, since)
    obj = {"reconcile": r, "by_bucket": metrics.summary(c, "bucket", since), "by_agent_outcomes": metrics.summary(c, "agent", since),
           "by_agent_attempts": metrics.attempts_by_agent(c, since),
           "verification_economy": metrics.verification_economy(c, since)}
    if args.table:
        print(format_ledger_table(obj["by_bucket"], r))
    else:
        _print(obj, True) if args.json else print(json.dumps(obj, indent=1, default=str))
    return 0 if r["ok"] else 1


LEDGER_COLUMNS = ("bucket", "outcomes", "accepted", "tokens_per_accepted", "work_tokens_per_accepted", "token_coverage")


def format_ledger_table(summary_rows, reconcile_result) -> str:
    """Pure: one aligned row per bucket (None shown as '-'), then 'reconcile: ok' or 'reconcile: FAILED <checks>'."""
    cells = [list(LEDGER_COLUMNS)] + [["-" if row.get(k) is None else str(row[k]) for k in LEDGER_COLUMNS]
                                      for row in summary_rows]
    widths = [max(len(r[i]) for r in cells) for i in range(len(LEDGER_COLUMNS))]
    lines = ["  ".join(v.ljust(w) if i == 0 else v.rjust(w) for i, (v, w) in enumerate(zip(r, widths))).rstrip()
             for r in cells]
    failed = [name for name, passed in (reconcile_result.get("checks") or {}).items() if not passed]
    if reconcile_result.get("ok") and not failed:
        lines.append("reconcile: ok")
    else:
        lines.append("reconcile: FAILED " + " ".join(failed) if failed else "reconcile: FAILED")
    return "\n".join(lines)


def cmd_ctxecon(args, s):
    """Cache / call / latency / waste per accepted outcome, per agent."""
    from . import ctxecon
    conn = _conn(s)
    out = ctxecon.report(conn, args.since)
    if args.baseline:
        out = ctxecon.baseline(conn, args.since)
    if args.diagnose:
        out["diagnostics"] = ctxecon.diagnose(conn, args.since)
    print(json.dumps(out, indent=1))
    return 0


def cmd_patterns(args, s):
    from . import patterns
    conn = _conn(s)
    patterns.sync(conn)
    rows = [r for r in patterns.report(conn) if not args.family or r["family"] == args.family]
    if args.json:
        print(db.dumps(rows))
        return
    for r in rows:
        t = r["telemetry"]
        print(f"{r['id']:<30} {r['family']:<12} {r['kind']:<10} {r['status']:<12} {r['mode']:<8} "
              f"calls={t['live_calls']:<4} cache={t['cache_hits']:<4} p50={t['p50_ms']} outcomes={t['verified_outcomes']}")


def cmd_champions(args, s):
    from . import champions
    for r in champions.table(_conn(s)):
        print(f"{r['bucket']:<16} {r['role']:<10} {r['agent_id']:<42} n={r['verified_samples']:<3} "
              f"p={r['p_accept']:<6} lower={r['lower_bound']}")


def cmd_priors(args, s):
    from . import priors
    if args.action == "refresh":
        from . import registry
        agents = [a["agent_id"] for a in registry.all_agents(_conn(s))]
        print(json.dumps(priors.refresh(agents=agents, lister=priors.fetch_list), indent=2))
    else:
        for m in priors.view([])["models"]:
            print(f"{m['alias']:<26} {str(m['slug']):<24} ii={m['intelligence_index']} tb40={m['terminal_bench_40']} "
                  f"speed={m['output_speed']} fetched={m['fetched_at']}")


def cmd_router(args, s):
    c = _plane(args, s)
    cur = c.get("/router/overview")["policy"]
    if args.action == "set":
        body = {}
        if args.pin or args.unpin:
            pins = {**cur["pinned"], **dict(x.split("=", 1) for x in args.pin or [])}
            body["pinned"] = {k: v for k, v in pins.items() if k not in (args.unpin or [])}
        if args.exclude is not None:
            body["excluded_agents"] = [x for x in args.exclude if x != "none"]
        for k in ("exploration_rate", "cost_weight"):
            if (v := getattr(args, k)) is not None:
                body[k] = None if v < 0 else v    # negative = back to the built-in constant
        _print(c.post("/router/policy", body), True)
    else:
        _print({"policy": cur}, True)


def cmd_plane(args, s):
    c = _plane(args, s)
    if args.action == "set":
        if args.n is None:
            raise SystemExit("usage: intentocracy plane concurrency set N  (1..10)")
        _print(c.post("/plane/concurrency", {"max_concurrent": args.n}), True)
    else:
        _print(c.get("/plane/concurrency"), True)


def cmd_titles(args, s):
    from . import titles
    print(json.dumps(titles.backfill(_conn(s), s, limit=args.limit, heuristic_only=args.heuristic_only), indent=2))


def cmd_replay(args, s):
    from . import champions
    c = _plane(args, s)
    if c:
        if args.enqueue:
            print(c.post("/replay/enqueue", {"limit": args.enqueue}))
        if args.run:
            for r in c.post("/replay/run", {"limit": args.run}, timeout=s.run_timeout_s * args.run + 60):
                print(r)
        return
    conn = _conn(s)
    if args.enqueue:
        print({"queued": champions.enqueue_coverage_replays(conn, args.enqueue)})
    for row in conn.execute("SELECT replay_id FROM night_replay_queue WHERE status='queued' LIMIT ?", (args.run,)).fetchall():
        print(orchestrator.execute_replay(conn, s, row[0]))


def cmd_workflows(args, s):
    for r in _conn(s).execute("""SELECT signature, exemplar, agent_id, hits, successes, failures, invalid_reason
                                 FROM workflow_cache ORDER BY last_used DESC LIMIT 30"""):
        state = f"INVALID ({r['invalid_reason']})" if r["invalid_reason"] else "valid"
        print(f"{r['signature'][:10]} {r['agent_id']:<36} hits={r['hits']} ok={r['successes']} fail={r['failures']} "
              f"{state} :: {r['exemplar'][:60]}")


def cmd_permit(args, s):
    from . import security
    c = _plane(args, s)
    body = {"subject": args.subject, "capability": args.capability, "scope": args.scope,
            "ttl_hours": None if args.ttl_hours == 0 else args.ttl_hours}
    pid = c.post("/permissions/grant", body)["permission_id"] if c else security.grant(
        _conn(s), args.subject, args.capability, scope=args.scope, ttl_hours=body["ttl_hours"])
    print(f"granted {args.capability} to {args.subject} on {args.scope}: {pid}")


def cmd_revoke(args, s):
    from . import security
    c = _plane(args, s)
    c.post(f"/permissions/{args.permission_id}/revoke") if c else security.revoke(_conn(s), args.permission_id)
    print(f"revoked {args.permission_id}")


def cmd_audit(args, s):
    from . import security
    _print(security.audit(_conn(s), args.run_id), True)


def cmd_agent(args, s):
    c = _plane(args, s)
    on = args.unfiltered == "on"
    if c:
        print(c.post(f"/agents/{args.agent_id}/unfiltered", {"on": on}))
    else:
        conn = _conn(s)
        conn.execute("UPDATE agents SET unfiltered=? WHERE agent_id=?", (int(on), args.agent_id))
        db.record_event(conn, "security.unfiltered", {"agent_id": args.agent_id, "on": on})
        print({"agent_id": args.agent_id, "unfiltered": on})


def cmd_night(args, s):
    c = _plane(args, s)
    if args.action == "status":
        _print(c.get("/night"), True)
    else:
        _print(c.post(f"/night/{args.action}", timeout=s.run_timeout_s + 60), True)


def cmd_improvements(args, s):
    c = _plane(args, s)
    for verb in ("rollback", "approve", "reject"):
        if getattr(args, verb):
            print(c.post(f"/improvements/{getattr(args, verb)}/{verb}"))
            return
    for r in c.get("/improvements"):
        print(f"{r['improvement_id']} {r['kind']:<8} {r['status']:<11} {r['key']:<40} {r['old_value']} -> {r['new_value']} "
              f"baseline={r['baseline']} observed={r['observed']} :: {r['rationale'][:80]}")


def cmd_system(args, s):
    from pathlib import Path
    from . import sysrouter
    c, proj = _plane(args, s), str(Path(args.project).expanduser().resolve())
    if args.action == "fix":
        if not args.key:
            raise SystemExit("system fix needs a problem key (see `intentocracy system`)")
        body = {"key": args.key, "agent": args.agent, "use_agent": args.router, "project": proj}
        if c:
            out = c.post("/system/fix", body, timeout=3 * s.run_timeout_s + 1200)
        else:
            conn = _conn(s)
            run = lambda b: orchestrator.run_intent(conn, s, b["text"], b["project"], allow_write=True, verify_cmds=[],  # noqa: E731
                                                    agent=b.get("agent"), ollaya=OllayaClient(s.ollaya_url, s.ollaya_model),
                                                    embedder=memory.embedder_from(s)).to_dict()
            out = sysrouter.fix(conn, args.key, agent=args.agent, use_agent=args.router, project=proj, runner=run)
        _print(out, args.json)
        return
    if args.action == "scan":
        out = c.post("/system/scan") if c else sysrouter.scan(_conn(s), stuck_s=3 * s.run_timeout_s)
        rows = out["open"]
    else:
        rows = (c.get("/system") if c else {"open": sysrouter.open_problems(_conn(s))})["open"]
        out = {"open": rows}
    if args.json:
        _print(out, True)
        return
    if args.action == "scan":
        print(f"opened {len(out['opened'])}, resolved {len(out['resolved'])}")
    for r in rows:
        how = "own fix or --agent" if r["own_fix"] else "--agent only"
        print(f"{r['state']:<8} {r['key']}  [{how}]\n         {r['description'][:200]}" + (f"\n         blocker: {r['blocker']}" if r["blocker"] else ""))
    if not rows:
        print("no open system problems")


def cmd_graph(args, s):
    from pathlib import Path
    from . import taskgraph

    action = getattr(args, "action", "summary") or "summary"

    if action == "mark":
        c = _plane(args, s)
        if c:
            c.post("/graph/mark", {"key": args.key, "state": args.state,
                                   "blocker": args.blocker, "executed_by": args.by})
            out = c.get("/graph")
        else:
            conn = _conn(s)
            mid = taskgraph.root(conn)
            taskgraph.mark(conn, mid, args.key, args.state, blocker=args.blocker, executed_by=args.by)
            out = taskgraph.summary(conn, mid)
        _print(out, True)
        return

    elif action == "add":
        c = _plane(args, s)
        desc = getattr(args, "desc", None) or getattr(args, "description", None) or args.state or args.key
        deps = getattr(args, "deps", None) or []
        acceptance = getattr(args, "acceptance", None) or []
        verification = getattr(args, "verify", None) or getattr(args, "verification", None) or []
        warn_weak(verification)
        value = getattr(args, "value", 5)
        risk = getattr(args, "risk", "low")
        scope = getattr(args, "scope", "M")
        executor_class = getattr(args, "executor_class", "any")
        body = {
            "key": args.key, "description": desc, "deps": deps,
            "acceptance": acceptance, "verification": verification,
            "value": value, "risk": risk, "scope": scope,
            "executor_class": executor_class,
        }
        if c:
            out = c.post("/graph/add", body)
        else:
            conn = _conn(s)
            mid = taskgraph.root(conn)
            tid = taskgraph.add(conn, mid, args.key, desc, deps=deps,
                                acceptance=acceptance, risk=risk, scope=scope,
                                executor_class=executor_class, verification=verification, value=value)
            out = {"task_id": tid, "key": args.key, "plan_key": args.key}
        _print(out, True)
        return

    elif action == "step":
        c = _plane(args, s)
        proj = str(Path(args.project).expanduser().resolve())
        if c:
            res = c.post("/graph/step", {"project": proj}, timeout=3 * s.run_timeout_s + 1200)
            if res and res.get("key") is None:
                res = None
        else:
            conn = _conn(s)
            mid = taskgraph.root(conn)
            def offline_runner(body_data):
                return orchestrator.run_intent(
                    conn, s, body_data["text"], body_data.get("project") or proj,
                    allow_write=bool(body_data.get("allow_write", True)),
                    read_only=bool(body_data.get("read_only", False)),
                    approve=bool(body_data.get("approve", False)),
                    verify_cmds=body_data.get("verify") or [],
                    ollaya=OllayaClient(s.ollaya_url, s.ollaya_model),
                    embedder=memory.embedder_from(s)
                ).to_dict()
            res = taskgraph.step(conn, mid, proj, offline_runner, ollaya=OllayaClient(s.ollaya_url, s.ollaya_model))
        print(json.dumps(res, indent=2, default=str) if res else "no runnable task")
        return

    elif action == "next":
        tasks = None
        if not getattr(args, "offline", False):
            from .daemon import Client
            cl = Client(s)
            if cl.available():
                tasks = cl.get(f"/graph/next?n={args.n}")
        if tasks is None:
            conn = _conn(s)
            mid = taskgraph.root(conn)
            tasks = taskgraph.ready(conn, mid)[:args.n]
        for t in tasks:
            print(f"{t['plan_key']:<28} v{t['value']} {t['scope']} {t['risk']:<6} {t['executor_class']:<10} {t['description'][:80]}")
        return

    elif action == "show":
        tasks = None
        if not getattr(args, "offline", False):
            from .daemon import Client
            cl = Client(s)
            if cl.available():
                try:
                    tasks = cl.get("/graph/tasks")
                except Exception:
                    pass
        if tasks is None:
            conn = _conn(s)
            mid = taskgraph.root(conn)
            tasks = taskgraph.tasks(conn, mid)
        for t in tasks:
            print(f"{t['state']:<8} {t['plan_key']:<28} deps={','.join(t['deps']) or '-'} {t['blocker'] or ''}")
        return

    out = None
    if not getattr(args, "offline", False):
        from .daemon import Client
        cl = Client(s)
        if cl.available():
            out = cl.get("/graph")
    if out is None:
        conn = _conn(s)
        mid = taskgraph.root(conn)
        out = taskgraph.summary(conn, mid)
    _print(out, True)


def cmd_session(args, s):
    from pathlib import Path
    from . import session
    _print(session.start(_conn(s), s, str(Path(args.project).expanduser().resolve())), True)


def cmd_daemon(args, s):
    from . import service
    from .daemon import serve
    if args.action == "run":
        print(f"intentocracy control plane on http://{s.host}:{s.port}", flush=True)
        serve(s)
    elif args.action == "install":
        print(service.install(s.home))
    elif args.action == "uninstall":
        print(service.uninstall())


def cmd_laya(args, s):
    """Laya telemetry: request count, latency, queue wait, cache hits, etc."""
    c = _plane(args, s)
    if c:
        obj = c.get("/laya")
    else:
        from . import plane
        obj = plane.get_laya_metrics(_conn(s))
    _print(obj, getattr(args, 'json', False))


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="intentocracy", description="Human intent governs; agents receive mandates.")
    p.add_argument("--version", action="version", version=f"intentocracy {__version__}")
    sub = p.add_subparsers(dest="cmd")

    def mutating(name, **kw):
        sp = sub.add_parser(name, **kw)
        sp.add_argument("--offline", action="store_true", help="bypass the control plane (recovery only)")
        return sp

    sub.add_parser("init", help="create/migrate the state database")
    b = sub.add_parser("backup", help="online backup of the state database")
    b.add_argument("dest")
    d = mutating("discover", help="reconcile the agent registry with this machine")
    d.add_argument("--probe", action="store_true", help="one tiny real round trip per agent (uses provider quota)")
    d.add_argument("--only", help="limit probing to agents whose id contains this text")
    r = mutating("run", help="express an intent")
    r.add_argument("intent")
    r.add_argument("--project", default=".")
    r.add_argument("--allow-write", action="store_true", help="grant filesystem_write (in an isolated worktree)")
    r.add_argument("--read-only", action="store_true", help="force a read-only mandate")
    r.add_argument("--approve", action="store_true", help="approve high/critical risk")
    r.add_argument("--verify", action="append", default=[], help="deterministic acceptance command (repeatable)")
    r.add_argument("--json", action="store_true")
    r.add_argument("--frontier", action="store_true", help="frontier problem: allow a bounded progressive swarm")
    r.add_argument("--decompose", action="store_true", help="plan into atomic tasks, executed one at a time")
    r.add_argument("--title", help="short human title (otherwise written by the background titler)")
    r.add_argument("--summary", help="one-sentence summary")
    r.add_argument("--re-target", help="authorized reverse engineering: the owned target")
    r.add_argument("--re-basis", help="authorization basis, e.g. 'user-owned software'")
    r.add_argument("--re-purpose", help="purpose, e.g. interoperability")
    for name in ("accept", "reject"):
        v = mutating(name, help=f"{name} a run as the Sovereign")
        v.add_argument("run_id")
        v.add_argument("--reason")
        if name == "reject":
            v.add_argument("--failure-type", default="MODEL")
    g = mutating("grant", help="grant a blocked mission what it lacked")
    g.add_argument("mission_id")
    g.add_argument("--approve", action="store_true")
    g.add_argument("--allow-write", action="store_true")
    g.add_argument("--read-only", action="store_true")
    g.add_argument("--verify", action="append", default=[])
    c = mutating("cancel", help="stop a mission or job")
    c.add_argument("ref")
    mutating("pause", help="pause non-critical work")
    mutating("resume")
    w = sub.add_parser("why", help="why was this agent chosen")
    w.add_argument("ref", help="run or mission id")
    st = sub.add_parser("status")
    st.add_argument("--limit", type=int, default=5)
    lb = sub.add_parser("leaderboard", help="task-specific agent standings")
    lb.add_argument("--bucket")
    lb.add_argument("--json", action="store_true")
    mm = mutating("memory", help="organizational memory")
    mm.add_argument("action", choices=["search", "reindex", "health"])
    mm.add_argument("query", nargs="?")
    mm.add_argument("-k", type=int, default=5)
    sk = mutating("skills", help="Skill Commons")
    sk.add_argument("action", choices=["list", "discover", "select"])
    sk.add_argument("query", nargs="?")
    sub.add_parser("calibration", help="Ollaya predictions vs verified outcomes")
    se = sub.add_parser("session", help="session start: constitution, discovery, health, compact project state")
    se.add_argument("--project", default=".")
    pt = sub.add_parser("patterns", help="DecisionPatternRegistry: kind, mode and measured telemetry per Ollaya pattern")
    pt.add_argument("--family")
    pt.add_argument("--json", action="store_true")
    lg = sub.add_parser("ledger", help="cost per accepted outcome, reconciled with the underlying runs")
    lg.add_argument("--since")
    lg.add_argument("--json", action="store_true")
    lg.add_argument("--table", action="store_true", help="aligned plain-text row per bucket plus the reconcile verdict")
    ce = sub.add_parser("ctxecon", help="context economics: cache hit, calls, latency, waste per accepted outcome")
    ce.add_argument("--since")
    ce.add_argument("--baseline", action="store_true", help="task signature x agent x risk x stage baseline with coverage and flags")
    ce.add_argument("--diagnose", action="store_true", help="measured causes for non-accepted opencode runs (archive only)")
    sub.add_parser("champions", help="champion / challenger per task bucket")
    pr = sub.add_parser("priors", help="external benchmark priors (refreshed daily by the daemon)")
    pr.add_argument("action", choices=["show", "refresh"], nargs="?", default="show")
    sub.add_parser("workflows", help="compiled workflow cache")
    la = sub.add_parser("laya", help="Laya telemetry: request count, latency, cache, queue")
    la.add_argument("--json", action="store_true")
    pm = mutating("permit", help="grant a privileged capability (scoped, expiring)")
    pm.add_argument("subject", help="agent id or *")
    pm.add_argument("capability")
    pm.add_argument("--scope", default="*", help="path prefix the grant applies to")
    pm.add_argument("--ttl-hours", type=float, default=24, help="0 = no expiry")
    rv = mutating("revoke", help="revoke a grant")
    rv.add_argument("permission_id")
    au = sub.add_parser("audit", help="who acted, under which mandate, with which permissions")
    au.add_argument("run_id")
    ag = mutating("agent", help="agent lanes")
    ag.add_argument("agent_id")
    ag.add_argument("--unfiltered", choices=["on", "off"], required=True)
    rp = mutating("replay", help="shadow / coverage replays (evidence only, never applied)")
    rp.add_argument("--enqueue", type=int, default=0, help="queue up to N coverage replays")
    rp.add_argument("--run", type=int, default=0, help="execute up to N queued replays now")
    ni = mutating("night", help="Night Ministry: bounded background evaluation")
    ni.add_argument("action", choices=["status", "tick", "enable", "disable"])
    im = mutating("improvements", help="self-improvement ledger (tunings and proposals)")
    im.add_argument("--rollback")
    im.add_argument("--approve")
    im.add_argument("--reject")
    gr = sub.add_parser("graph", help="development task graph: next / show / mark / add / step")
    gr.add_argument("action", nargs="?", default="summary", choices=["summary", "next", "show", "mark", "step", "add"])
    gr.add_argument("key", nargs="?")
    gr.add_argument("state", nargs="?")
    gr.add_argument("--blocker")
    gr.add_argument("--by")
    gr.add_argument("--project", default=".")
    gr.add_argument("--offline", action="store_true")
    gr.add_argument("-n", type=int, default=5)
    gr.add_argument("--desc")
    gr.add_argument("--deps", action="append", default=[])
    gr.add_argument("--acceptance", action="append", default=[])
    gr.add_argument("--verify", action="append", default=[])
    gr.add_argument("--value", type=int, default=5)
    gr.add_argument("--risk", default="low")
    gr.add_argument("--scope", default="M")
    gr.add_argument("--executor-class", default="any")
    gr.add_argument("--json", action="store_true")
    sy = mutating("system", help="system router: open problems / scan / fix KEY [--agent ID | --router]")
    sy.add_argument("action", nargs="?", default="list", choices=["list", "scan", "fix"])
    sy.add_argument("key", nargs="?")
    sy.add_argument("--agent", help="hand the problem to this agent instead of the system's own remedy")
    sy.add_argument("--router", action="store_true", help="hand the problem to the agent the router picks")
    sy.add_argument("--project", default=".")
    sy.add_argument("--json", action="store_true")
    ro = mutating("router", help="routing policy: `router policy show|set`")
    ro.add_argument("kind", choices=["policy"])
    ro.add_argument("action", choices=["show", "set"])
    ro.add_argument("--pin", action="append", metavar="BUCKET=AGENT")
    ro.add_argument("--unpin", action="append", metavar="BUCKET")
    ro.add_argument("--exclude", nargs="*", metavar="AGENT", help="replace the exclusion list (`none` clears it)")
    ro.add_argument("--exploration-rate", type=float, help="0..0.5, negative resets")
    ro.add_argument("--cost-weight", type=float, help="0..1, negative resets")
    pc = mutating("plane", help="control plane: `plane concurrency show|set N` (parallel missions, 1..10)")
    pc.add_argument("kind", choices=["concurrency"])
    pc.add_argument("action", choices=["show", "set"])
    pc.add_argument("n", nargs="?", type=int)
    tt = sub.add_parser("titles", help="human titles for intents")
    tt.add_argument("action", choices=["backfill"])
    tt.add_argument("--limit", type=int, default=20)
    tt.add_argument("--heuristic-only", action="store_true", help="no agent call: deterministic titles only")
    dm = sub.add_parser("daemon", help="the persistent control plane")
    dm.add_argument("action", choices=["run", "install", "uninstall"])

    args = p.parse_args(argv)
    s = load_settings()
    handlers = {"discover": cmd_discover, "run": cmd_run, "accept": cmd_verdict, "reject": cmd_verdict,
                "grant": cmd_grant, "cancel": cmd_cancel, "pause": cmd_pause, "resume": cmd_pause,
                "why": cmd_why, "status": cmd_status, "leaderboard": cmd_leaderboard, "daemon": cmd_daemon,
                "memory": cmd_memory, "skills": cmd_skills,
                "calibration": cmd_calibration, "patterns": cmd_patterns, "champions": cmd_champions, "priors": cmd_priors, "titles": cmd_titles, "router": cmd_router, "plane": cmd_plane, "replay": cmd_replay,
                "workflows": cmd_workflows, "permit": cmd_permit, "revoke": cmd_revoke, "audit": cmd_audit,
                "agent": cmd_agent, "night": cmd_night, "improvements": cmd_improvements,
                "session": cmd_session, "graph": cmd_graph, "system": cmd_system, "laya": cmd_laya, "ledger": cmd_ledger, "ctxecon": cmd_ctxecon}
    try:
        if args.cmd == "init":
            print(f"state: {s.db_path} (schema v{_conn(s).execute('PRAGMA user_version').fetchone()[0]})")
        elif args.cmd == "backup":
            db.backup(_conn(s), args.dest)
            print(f"backup: {args.dest}")
        elif args.cmd in handlers:
            return handlers[args.cmd](args, s) or 0
        else:
            p.print_help()
    except NoPlane as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    except RuntimeError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
