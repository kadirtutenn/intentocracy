"""The decision window: how much state + question one Ollaya decision can safely hold. Measured, never assumed.

Ollaya silently cuts input at the model's window and only says so afterwards (`state_truncated`). The server routes a
requested model (`laya`) to an effective one per input language, so the window that matters is the ROUTED model's, and it
differs (laya:en 512 tokens, laya:multilingual 1024) with different tokenizers. This module holds:

- WINDOWS: measured hard windows per effective model, bound to the server version and model digest they were measured
  on (`calibrate()` re-measures them live; `proven()` refuses to trust a table row once either has changed);
- estimate(): a deliberately pessimistic token estimator, validated against the server's own `input_tokens`
  (`calibrate()` fails if it ever under-estimates), because there is no tokenizer endpoint to ask first;
- limit(): the safe budget for one decision, with headroom reserved.

Nothing here truncates anything. The DecisionPlane compares and fails visibly; reduction is the caller's strategy."""
import re

# measured 2026-10-07 against Ollaya 0.7.1: smallest input where state_truncated flips to true, per effective model
WINDOWS = {
    "laya:en": {"window": 512, "server": "0.7.1", "digest": "9e5247e3c4f50122c3f8decd0bb1369dae719538582ae882436852e36e700c80"},
    "laya:multilingual": {"window": 1024, "server": "0.7.1",
                          "digest": "d4bbd188073b7b47a2e58d18eb2132354fa8a14feb1030a01e91494f7cacc8c7"},
}
# requested name -> the effective models the server may route it to (measured: `routing` in the response)
ROUTERS = {"laya": ("laya:en", "laya:multilingual"), "laya:latest": ("laya:en", "laya:multilingual")}
HEADROOM = 32        # tokens kept free of the window: estimator error, server-side framing, a longer question next time
SCAFFOLD = 32        # measured fixed framing per decision (31 for an empty state with a one-line question)
FALLBACK = min(w["window"] for w in WINDOWS.values())   # an unproven / unknown model is held to the smallest known window

_RUN = re.compile(r"[A-Za-z]+\d[A-Za-z0-9]*|\d[A-Za-z0-9]*[A-Za-z][A-Za-z0-9]*|[A-Za-z]+|\d|\n|[ \t]+|[^\sA-Za-z\d]|\s")


def estimate(text) -> int:
    """Pessimistic token count: prose words ~3 letters/token, mixed alphanumerics, digits, punctuation, newlines and
    indentation 1/char, non-ASCII 2/char; then +10% and +4. Never below the server's count on the calibration corpus."""
    if not isinstance(text, str):
        from . import db
        text = db.dumps(text)
    n = 0
    for m in _RUN.finditer(text):
        s = m.group()
        if s.isascii() and s.isalpha():
            n += -(-len(s) // 3)
        elif s.isascii() and s[0].isalnum():
            n += len(s)
        elif s[0] in " \t":
            n += 0 if len(s) == 1 else len(s)
        elif not s.isascii():
            n += 2
        else:
            n += 1
    return int(n * 1.1) + 4


def candidates(model: str | None) -> tuple[str, ...]:
    """Effective models a requested model can be answered by."""
    return ROUTERS.get(model, (model,)) if model else ()


def proven(effective: str, runtime: dict | None) -> bool:
    """Is the table row for this model measured on the model/server the runtime reports now?"""
    row = WINDOWS.get(effective)
    return bool(row and runtime and runtime.get("server") == row["server"]
                and (runtime.get("models") or {}).get(effective) == row["digest"])


def window_for(effective: str | None, runtime: dict | None = None) -> tuple[int, bool]:
    """(hard window tokens, proven). Unproven or unknown -> the smallest measured window, never a guess upward."""
    if effective in WINDOWS and (runtime is None or proven(effective, runtime)):
        return WINDOWS[effective]["window"], runtime is not None
    return FALLBACK, False


def limit(model: str | None, runtime: dict | None = None) -> dict:
    """Safe budget for ONE decision (state + one question + framing) before the call, when the route is not yet known:
    the smallest window among everything `model` may route to."""
    cands = candidates(model) or (None,)
    wins = [window_for(c, runtime) for c in cands]
    window = min(w for w, _ in wins)
    return {"window": window, "safe": window - HEADROOM, "proven": all(p for _, p in wins) and runtime is not None,
            "candidates": list(cands)}


def cost(state, questions: dict) -> dict:
    """Estimated tokens for the state and for the largest single question (every question re-reads the state)."""
    q = max((estimate(spec) for spec in questions.values()), default=0)
    s = estimate(state)
    return {"state": s, "question": q, "total": s + q + SCAFFOLD}


# --- live calibration: the proof that WINDOWS and estimate() still hold ------------------------------------------------
PROBE_Q = {"type": "noul", "instructions": "Is this about code?", "criteria": {"yes": "code", "no": "not code"}}
PROBES = {"prose": "The quick brown fox jumps over the lazy dog while the committee reviews budget items. ",
          "code": "def f(x):\n    return {k: v for k, v in x.items() if v is not None}  # filter\n",
          "json": '{"a": [1, 2, 3], "k": {"x": null, "y": "z"}}',
          "turkish": "Bu hatayı düzeltmek için önce günlük kayıtlarını inceleyip sonra testleri çalıştırın. ",
          "hex": "9e5247e3c4f50122c3f8decd0bb1369dae719538582ae882436852e36e700c80",
          "digits": "1234567890", "indent": "        x\n", "cjk": "修复解析器中的错误并运行测试"}


def calibrate(client_for, runtime: dict, *, corpus: list[str] = ()) -> dict:
    """Re-measure every effective model against the live server. `client_for(model)` returns an OllayaClient pinned to
    that model. Per model: the largest repeat count of each probe that is NOT truncated, the estimator's worst ratio
    estimated/actual over probes and `corpus`, and whether the table row still matches the runtime. A report, no side effects."""
    report = {"runtime": runtime, "models": {}, "ok": True}
    for model, row in WINDOWS.items():
        c = client_for(model)

        def run(state):
            _, _, meta = c.decide_full(state, {"q": PROBE_Q})
            return meta
        base = run("")["input_tokens"]
        edge, worst = {}, 99.0
        for name, unit in PROBES.items():
            lo, hi = 1, 2
            while not run(unit * hi)["state_truncated"] and hi < 4096:
                hi *= 2
            while lo < hi:
                mid = (lo + hi) // 2
                lo, hi = (lo, mid) if run(unit * mid)["state_truncated"] else (mid + 1, hi)
            ok = run(unit * (lo - 1)) if lo > 1 else run("")
            edge[name] = {"ok_chars": len(unit) * (lo - 1), "ok_tokens": ok["input_tokens"]}
        for text in [*PROBES.values(), *(PROBES[k] * 5 for k in PROBES), *corpus]:
            meta = run(text)
            if not meta["state_truncated"]:
                worst = min(worst, estimate(text) / max(1, meta["input_tokens"] - base))
        measured = max(e["ok_tokens"] for e in edge.values())
        entry = {"window_ok": measured <= row["window"] and measured >= row["window"] - HEADROOM,
                 "measured_max_ok_tokens": measured, "table_window": row["window"], "edge": edge,
                 "estimator_worst_ratio": round(worst, 2), "estimator_safe": worst >= 1.0, "empty_state_tokens": base,
                 "binding_current": proven(model, runtime)}
        report["models"][model] = entry
        report["ok"] &= entry["window_ok"] and entry["estimator_safe"] and entry["binding_current"]
    return report
