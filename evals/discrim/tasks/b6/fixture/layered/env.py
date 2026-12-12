"""Configuration overrides from environment variables.

APP__DB__PORT=5433 becomes the override ("db", "port") -> 5433.
"""


def coerce(text):
    """Turn an environment string into a bool, int, float or str."""
    low = text.lower()
    if low in ("true", "false"):
        return low == "true"
    try:
        return int(text)
    except ValueError:
        pass
    try:
        return float(text)
    except ValueError:
        return text


def env_overrides(environ, prefix="APP"):
    """Sorted list of (path, value) pairs taken from `environ`."""
    out = []
    for key in sorted(environ):
        if not key.startswith(prefix):
            continue
        rest = key[len(prefix):].lstrip("_")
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
