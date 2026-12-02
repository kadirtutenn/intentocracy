"""Provider API keys the user hands to Core, for agent CLIs that should bill an API key instead of their own login.

Kept in ~/.intentocracy/keys.json (0600), never in the database, events or logs. Core only passes them to the agent
processes it starts, as the environment variables each CLI already reads; the API never returns a stored key.
"""
import json
import os
import re
from pathlib import Path

from .config import load_settings

# provider -> (label, env vars the agent CLIs read). Codex exec reads CODEX_API_KEY; OpenCode reads all four.
PROVIDERS = {
    "anthropic": ("Anthropic", ("ANTHROPIC_API_KEY",)),
    "openai": ("OpenAI", ("OPENAI_API_KEY", "CODEX_API_KEY")),
    "google": ("Google Gemini", ("GEMINI_API_KEY",)),
    "openrouter": ("OpenRouter", ("OPENROUTER_API_KEY",)),
}
_VALID = re.compile(r"[\x21-\x7e]{16,512}")   # printable ASCII, no spaces or newlines


def _path(home: Path | None) -> Path:
    return (home or load_settings().home) / "keys.json"


def _load(home: Path | None = None) -> dict[str, str]:
    try:
        data = json.loads(_path(home).read_text())
    except (OSError, ValueError):
        return {}
    return {k: v for k, v in data.items() if k in PROVIDERS and isinstance(v, str)} if isinstance(data, dict) else {}


def _save(keys: dict[str, str], home: Path | None) -> None:
    p = _path(home)
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix(".tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(keys, f)
    os.chmod(tmp, 0o600)
    os.replace(tmp, p)


def listing(home: Path | None = None) -> list[dict]:
    """What the UI may show: which providers have a key and its last four characters, never the key."""
    keys = _load(home)
    return [{"provider": p, "label": label, "env": list(env), "set": p in keys,
             "hint": f"…{keys[p][-4:]}" if p in keys else None} for p, (label, env) in PROVIDERS.items()]


def put(provider: str, key: str, home: Path | None = None) -> dict:
    if provider not in PROVIDERS:
        raise ValueError(f"unknown provider {provider!r}; one of {', '.join(PROVIDERS)}")
    key = (key or "").strip()
    if not _VALID.fullmatch(key):
        raise ValueError("key must be 16-512 printable characters without spaces")
    _save({**_load(home), provider: key}, home)
    return next(r for r in listing(home) if r["provider"] == provider)


def remove(provider: str, home: Path | None = None) -> dict:
    if provider not in PROVIDERS:
        raise ValueError(f"unknown provider {provider!r}")
    keys = _load(home)
    keys.pop(provider, None)
    _save(keys, home)
    return next(r for r in listing(home) if r["provider"] == provider)


def agent_env(base=None, home: Path | None = None) -> dict[str, str]:
    """The environment for an agent process: the daemon's own, plus every stored key under the names its CLI reads."""
    env = dict(os.environ if base is None else base)
    for p, key in _load(home).items():
        env.update({name: key for name in PROVIDERS[p][1]})
    return env


def scrub(text: str | None, home: Path | None = None) -> str | None:
    """Removes stored keys verbatim from agent output, whatever their format."""
    for key in _load(home).values() if text else ():
        text = text.replace(key, "[REDACTED]")
    return text
