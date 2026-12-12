"""Configuration overrides from environment variables.

APP__DB__PORT=5433 becomes the override ("db", "port") -> 5433.
"""

import re

_INT = re.compile(r"-?[0-9]+")
_FLOAT = re.compile(r"-?[0-9]+\.[0-9]+")


def coerce(text):
    """Turn an environment string into a bool, int, float or str."""
    low = text.lower()
    if low in ("true", "false"):
        return low == "true"
    if _INT.fullmatch(text):
        return int(text)
    if _FLOAT.fullmatch(text):
        return float(text)
    return text


def env_overrides(environ, prefix="APP"):
    """Sorted list of (path, value) pairs taken from `environ`."""
    out = []
    for key in sorted(environ):
        if not key.startswith(prefix + "__"):
            continue
        rest = key[len(prefix) + 2:]
        path = tuple(part.lower() for part in rest.split("__"))
        if not rest or not all(path):
            continue
        out.append((path, coerce(environ[key])))
    return out


def apply_overrides(config, overrides):
    """Write each (path, value) pair into `config`, creating dicts on the way."""
    for path, value in overrides:
        node = config
        for part in path[:-1]:
            child = node.get(part)
            if not isinstance(child, dict):
                child = node[part] = {}
            node = child
        node[path[-1]] = value
    return config
