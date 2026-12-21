"""Adapters around existing agent runtimes. Command shapes and output parsing come from probed real output
(tests/fixtures/*.out), never from guesses. Every runtime gets stdin closed: codex and opencode block on it."""
import json
import os
import signal
import subprocess
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

from . import keys, sandbox, security


@dataclass
class ExecResult:
    exit_code: int | None
    stdout: str
    stderr: str
    wall_time_s: float
    timed_out: bool = False
    final_text: str | None = None
    usage: dict = field(default_factory=dict)
    error: str | None = None


TELEMETRY = "usage/2"


FIELDS = ("input_fresh_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens", "reasoning_tokens", "total_tokens")


def usage2(*, fresh=None, cache_read=None, cache_write=None, output=None, reasoning=None, total=None,
           total_source=None, derived=(), **extra) -> dict:
    """Normalized token telemetry. Meanings were measured from real CLI output (tests/fixtures/*_reasoning.out):
    input_fresh_tokens = input not served from cache; cache_read_tokens / cache_write_tokens = cache traffic;
    output_tokens = all generated tokens INCLUDING reasoning; reasoning_tokens = the reasoning subset;
    total_tokens = everything the provider processed, by that provider's own documented relation (total_source).
    A field a runtime does not report stays None; it is never assumed to be 0.
    `sources` says where each field came from: reported (the provider's own number), derived (computed from reported
    numbers by the documented relation, named in `derived`) or unavailable (None). `model_calls` is the number of model
    requests when the runtime lets us count them (`model_calls_source`); a conversation-turn counter is not that."""
    u = {"telemetry": TELEMETRY, "input_fresh_tokens": fresh, "cache_read_tokens": cache_read,
         "cache_write_tokens": cache_write, "output_tokens": output, "reasoning_tokens": reasoning,
         "total_tokens": total, "total_source": total_source, "prefill_tokens": None, **extra}
    u["sources"] = {k: "unavailable" if u[k] is None else "derived" if k in derived else "reported" for k in FIELDS}
    return u


def _sum(*xs):
    return None if any(x is None for x in xs) else sum(xs)


def _json_lines(text: str):
    for line in text.splitlines():
        line = line.strip()
        if line.startswith("{"):
            try:
                yield json.loads(line)
            except ValueError:
                continue


CLAUDE_TOOLS = "Read,Grep,Glob,Bash,WebFetch,WebSearch"   # what a worker needs; no subagents, todo lists or notebooks


class Claude:
    def command(self, agent, prompt, workdir, write, out_file, timeout_s, effort=None, allow=()):
        # --safe-mode: the Context Compiler decides worker context; user CLAUDE.md/hooks/skills are not inherited
        # (measured: -37% input tokens, -56% cost on the same probe). OAuth auth still works, unlike --bare.
        return ["claude", "-p", prompt, "--output-format", "json", "--model", agent["model"],
                "--permission-mode", "acceptEdits" if write else "plan", "--safe-mode", "--no-session-persistence",
                # tool definitions ride on EVERY model call. Measured (haiku probe, 2026-12-07): the default set makes a
                # one-turn request ~30.3k tokens, this set ~9.5k (read) / ~10k (write); web access kept (~1k)
                "--tools", CLAUDE_TOOLS + (",Edit,Write" if write else ""),
                *(["--effort", effort] if effort else []),
                # least privilege: only the exact verification commands the mandate admits, nothing else in the shell
                *(["--allowedTools", *[f"Bash({c})" for c in allow]] if allow and write else [])]

    def extract(self, stdout, out_file):
        try:
            d = json.loads(stdout)
        except ValueError:
            return None, {}, "unparseable claude output"
        u = d.get("usage") or {}
        # claude: input_tokens excludes cache; thinking is a subset of output_tokens
        f, r, w, o = (u.get("input_tokens"), u.get("cache_read_input_tokens"), u.get("cache_creation_input_tokens"),
                      u.get("output_tokens"))
        usage = usage2(fresh=f, cache_read=r, cache_write=w, output=o,
                       reasoning=(u.get("output_tokens_details") or {}).get("thinking_tokens"),
                       total=_sum(f, r, w, o), total_source="input+cache_read+cache_write+output",
                       turns=d.get("num_turns"), model_calls=d.get("num_turns"), model_calls_source="reported",
                       derived=("total_tokens",),
                       # largest single model call: the number a context window has to hold
                       peak_context_tokens=max((sum(it.get(k) or 0 for k in ("input_tokens", "cache_read_input_tokens",
                                                "cache_creation_input_tokens")) for it in d.get("iterations") or u.get("iterations") or []), default=None),
                       context_window=max((m.get("contextWindow") or 0 for m in (d.get("modelUsage") or {}).values()), default=0) or None,
                       monetary_estimated_usd=d.get("total_cost_usd"),  # list-price estimate, not a known charge
                       permission_denials=len(d.get("permission_denials") or [])) if u else {}
        err = (d.get("result") or d.get("subtype") or "claude error") if d.get("is_error") else None
        return d.get("result"), usage, err


class Codex:
    def command(self, agent, prompt, workdir, write, out_file, timeout_s, effort=None):
        return ["codex", "exec", "--json", "--skip-git-repo-check", "-m", agent["model"],
                *(["-c", f'model_reasoning_effort="{effort}"'] if effort else []),
                "-s", "workspace-write" if write else "read-only", "-C", str(workdir), "-o", str(out_file), prompt]

    def extract(self, stdout, out_file):
        usage, err, last_msg, tools = {}, None, None, 0
        for ev in _json_lines(stdout):
            if ev.get("type") == "item.completed" and (ev.get("item") or {}).get("type") not in ("agent_message", "reasoning"):
                tools += 1
            if ev.get("type") == "turn.completed":
                u = ev.get("usage") or {}
                # codex: input_tokens INCLUDES cached_input_tokens; reasoning_output_tokens is a subset of output
                inp, cached = u.get("input_tokens"), u.get("cached_input_tokens")
                usage = usage2(fresh=None if inp is None or cached is None else inp - cached, cache_read=cached,
                               output=u.get("output_tokens"), reasoning=u.get("reasoning_output_tokens"),
                               total=_sum(inp, u.get("output_tokens")), total_source="input(incl. cached)+output",
                               derived=("input_fresh_tokens", "total_tokens"), tool_calls=tools)  # model requests: not exposed
            elif ev.get("type") in ("turn.failed", "error"):
                err = str((ev.get("error") or {}).get("message") or ev.get("message"))[:500]
            elif ev.get("type") == "item.completed" and (ev.get("item") or {}).get("type") == "agent_message":
                last_msg = ev["item"].get("text")
        p = Path(out_file)
        final = p.read_text() if p.exists() and p.stat().st_size else last_msg
        return final, usage, None if final else err


class OpenCode:
    def command(self, agent, prompt, workdir, write, out_file, timeout_s, effort=None):  # no effort control
        role = agent["metadata"]["role"]
        return ["opencode", "run", "--format", "json", "--agent", role, "-m", agent["model"], prompt]   # cwd is the workdir; opencode 2.x dropped --dir

    def extract(self, stdout, out_file):
        texts, err, steps, tools = [], None, [], 0
        for ev in _json_lines(stdout):
            part = ev.get("part") or {}
            if ev.get("type") == "text":
                texts.append(part.get("text", ""))
            elif ev.get("type") == "step_finish":
                steps.append(part)
            elif ev.get("type") == "tool_use":
                tools += 1
            elif ev.get("type") == "error":
                e = ev.get("error") or {}
                err = str((e.get("data") or {}).get("message") or e.get("message") or e.get("name") or "opencode error")[:500]  # 2.x: error.message
        final = "\n".join(texts) or None
        usage = {}
        if steps:
            # opencode: total = input + output + reasoning + cache.read + cache.write; reasoning is NOT inside output
            tk = lambda k: sum((s.get("tokens") or {}).get(k) or 0 for s in steps)  # noqa: E731
            ck1 = lambda s, k: ((s.get("tokens") or {}).get("cache") or {}).get(k) or 0  # noqa: E731
            ck = lambda k: sum(ck1(s, k) for s in steps)  # noqa: E731
            ctx = [((s.get("tokens") or {}).get("input") or 0) + ck1(s, "read") + ck1(s, "write") for s in steps]
            # every step_finish is ONE model request and its `total` is that request's own context (measured: monotone
            # 46k -> 113k, not cumulative), so the sums below are sums over requests, never double counts
            usage = usage2(fresh=tk("input"), cache_read=ck("read"), cache_write=ck("write"),
                           output=tk("output") + tk("reasoning"), reasoning=tk("reasoning"), total=tk("total"),
                           total_source="reported", derived=("output_tokens",),
                           turns=len(steps), model_calls=len(steps), model_calls_source="derived", tool_calls=tools,
                           usage_scope="sum_of_requests", first_request_tokens=ctx[0], peak_context_tokens=max(ctx),
                           monetary_known_usd=sum(s.get("cost") or 0 for s in steps))
        return final, usage, None if final else err


# Sovereign decision 2026-10-15 (ADR-015): agy's default identity runs the low-effort flash model.
AGY_DEFAULT_MODEL = "gemini-3.8-flash-low"


class Agy:
    def command(self, agent, prompt, workdir, write, out_file, timeout_s, effort=None):
        cmd = ["agy", "-p", prompt, "--output-format", "json", "--print-timeout", f"{int(timeout_s)}s"]
        if effort:
            cmd += ["--effort", effort]  # low|medium|high|xhigh|max; model ids like *-flash-high already pin it
        model = AGY_DEFAULT_MODEL if agent["model"] == "default" else agent["model"]
        cmd += ["--model", model]
        return cmd + (["--dangerously-skip-permissions"] if write else [])

    def extract(self, stdout, out_file):
        try:
            d = json.loads(stdout)
        except ValueError:
            return None, {}, "unparseable agy output"
        u = d.get("usage") or {}
        # agy: total = input + output; thinking is a subset of output. input EXCLUDES cache reads: measured on the ledger,
        # cache_read > input in 186 of the 191 agy runs that report cache (impossible if input included it), so
        # total_tokens is cache-free too. `num_turns` counts conversation turns (always 1), not model requests.
        usage = usage2(fresh=u.get("input_tokens"), cache_read=u.get("cache_read_tokens"), cache_write=None,
                       output=u.get("output_tokens"), reasoning=u.get("thinking_tokens"),
                       total=u.get("total_tokens"), total_source="input+output (cache reads excluded)",
                       conversation_turns=d.get("num_turns")) if u else {}
        err = None if d.get("status") == "SUCCESS" else str(d.get("error") or d.get("status") or "agy error")  # `error` carries quota/auth text
        denied = d.get("denied_actions") or []
        if err is None and not d.get("response") and denied:   # headless mode auto-denies tools: an empty reply is not a result
            err = "permission denied in headless mode: " + ", ".join(sorted({str(x.get("action")) for x in denied}))
        return d.get("response"), usage, err


# Runtimes that read the OPERATOR's global config (instructions, skills, plugins, MCP servers with their credentials) and so
# feed it to every worker request. Measured on the same trivial prompt: opencode 43.6k -> 14.3k tokens per request with an
# empty XDG_CONFIG_HOME (the 29k difference was the operator's two MCP servers' tool definitions + skills), re-read on every
# model call. claude gets the same isolation from --safe-mode; worker context is the Context Compiler's decision.
ISOLATE_CONFIG = ("opencode",)

MAX_WANDER_STEPS = 30   # tool steps a writing agent may take without one edit; every step re-reads the whole growing context
EDIT_TOOLS = ("edit", "write", "patch", "multiedit", "apply_patch")


class Wandered(Exception):
    def __init__(self, steps: int, out: str, err: str):
        super().__init__(f"no edit after {steps} tool steps")
        self.steps, self.out, self.err = steps, out, err


def _kill_group(proc) -> None:
    """A worker is a tree (sandbox-exec -> CLI -> tool shells): killing only the top leaves orphans that keep spending
    tokens and writing the worktree. Workers start in their own session, so the whole group goes."""
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        proc.kill()
    proc.wait()


def _run_group(cmd, *, cwd, timeout, env=None):
    """subprocess.run(capture_output, text, stdin=DEVNULL, timeout) whose timeout kills the worker's whole process group."""
    with subprocess.Popen(cmd, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                          start_new_session=True, env=env) as proc:
        try:
            out, err = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            _kill_group(proc)
            out, err = proc.communicate()
            raise subprocess.TimeoutExpired(cmd, timeout, out, err)
    return subprocess.CompletedProcess(cmd, proc.returncode, out, err)


def _run_watched(cmd, *, cwd, timeout, limit=MAX_WANDER_STEPS, env=None):
    """subprocess.run for opencode (one JSON event per line) that also stops an agent exploring without ever editing.
    ponytail: counts tool events, not edits made through `shell` (sed -i, tee); those count as steps, so a shell-editing
    agent trips the cap too. Raise MAX_WANDER_STEPS or parse shell commands if that proves a false positive."""
    import threading
    proc = subprocess.Popen(cmd, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                            start_new_session=True, env=env)
    out: list[str] = []
    err: list[str] = []
    seen = {"steps": 0, "edits": 0}

    def pump_out():
        for line in proc.stdout:
            out.append(line)
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            if ev.get("type") == "tool_use":
                seen["steps"] += 1
                if str((ev.get("part") or {}).get("tool", "")).lower() in EDIT_TOOLS:
                    seen["edits"] += 1

    threads = [threading.Thread(target=pump_out, daemon=True), threading.Thread(target=lambda: err.extend(proc.stderr), daemon=True)]
    for t in threads:
        t.start()
    t0 = time.monotonic()
    while proc.poll() is None:
        if time.monotonic() - t0 > timeout:
            _kill_group(proc)
            for t in threads:
                t.join(2)
            raise subprocess.TimeoutExpired(cmd, timeout, "".join(out), "".join(err))
        if seen["steps"] >= limit and not seen["edits"]:
            _kill_group(proc)
            for t in threads:
                t.join(2)
            raise Wandered(seen["steps"], "".join(out), "".join(err))
        time.sleep(0.5)
    for t in threads:
        t.join(5)
    return subprocess.CompletedProcess(cmd, proc.returncode, "".join(out), "".join(err))

ADAPTERS = {"claude": Claude(), "codex": Codex(), "opencode": OpenCode(), "agy": Agy()}


def execute(agent: dict, prompt: str, workdir: Path, *, write: bool, timeout_s: int, run=subprocess.run,
            effort: str | None = None, allow=()) -> ExecResult:
    adapter = ADAPTERS[agent["adapter"]]
    with tempfile.TemporaryDirectory(prefix="intentocracy-") as tmp:
        out_file = Path(tmp) / "last_message.txt"
        # worker verification scope is expressible only for runtimes whose CLI can allow exact commands (claude);
        # the OS-sandboxed and codex runtimes keep host-only verification rather than a broader grant
        cmd = adapter.command(agent, prompt, workdir, write, out_file, timeout_s, effort,
                              **({"allow": allow} if agent["adapter"] == "claude" else {}))
        if agent["adapter"] in ISOLATE_CONFIG:
            (Path(tmp) / "xdg-config").mkdir()
            cmd = ["env", f"XDG_CONFIG_HOME={Path(tmp) / 'xdg-config'}", *cmd]  # under the temp dir the sandbox already allows
        if agent["adapter"] in sandbox.STATE_DIRS and sandbox.available():
            cmd = sandbox.wrap(cmd, agent["adapter"], Path(workdir), write)  # the OS, not the model, holds the line
        t0 = time.monotonic()
        try:
            if write and agent["adapter"] == "opencode" and run is subprocess.run:   # injected fakes keep their own behaviour
                p = _run_watched(cmd, cwd=str(workdir), timeout=timeout_s, env=keys.agent_env())
            elif run is subprocess.run:
                p = _run_group(cmd, cwd=str(workdir), timeout=timeout_s, env=keys.agent_env())
            else:   # injected fakes keep their own behaviour
                p = run(cmd, cwd=str(workdir), capture_output=True, text=True, timeout=timeout_s, stdin=subprocess.DEVNULL)
        except Wandered as e:
            usage = adapter.extract(e.out, Path(tmp) / "last_message.txt")[1]
            return ExecResult(None, security.redact(keys.scrub(e.out)), security.redact(keys.scrub(e.err)), time.monotonic() - t0,
                              usage={**usage, "usage_partial": True} if usage else {}, error=f"{e} (killed: exploring without editing)")
        except subprocess.TimeoutExpired as e:
            out, err = (x.decode(errors="replace") if isinstance(x, bytes) else x or "" for x in (e.stdout, e.stderr))
            # the tokens a killed run already spent are real: read what it streamed; the unfinished request is missing,
            # so this is a lower bound (usage_partial), not a complete count
            usage = adapter.extract(out, Path(tmp) / "last_message.txt")[1]
            return ExecResult(None, security.redact(keys.scrub(out)), security.redact(keys.scrub(err)), time.monotonic() - t0, timed_out=True,
                              usage={**usage, "usage_partial": True} if usage else {}, error=f"timed out after {timeout_s}s")
        except FileNotFoundError as e:
            return ExecResult(None, "", "", time.monotonic() - t0, error=f"missing binary: {e}")
        wall = time.monotonic() - t0
        final, usage, err = adapter.extract(p.stdout, out_file)
    stdout, stderr, final = (security.redact(keys.scrub(x)) for x in (p.stdout, p.stderr, final))
    if err is None and p.returncode != 0 and not final:
        err = (p.stderr.strip().splitlines() or [f"exit {p.returncode}"])[-1][:500]
    return ExecResult(p.returncode, stdout, stderr, wall, final_text=final, usage=usage, error=security.redact(err))
