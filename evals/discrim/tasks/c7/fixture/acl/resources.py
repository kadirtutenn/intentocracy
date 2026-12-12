"""Resource paths: "/", "/org", "/org/acme/doc-1", ..."""


def normalize(path):
    """'/a//b/' -> '/a/b'. Paths must be absolute strings."""
    if not isinstance(path, str) or not path.startswith("/"):
        raise ValueError(f"resource paths are absolute, got {path!r}")
    parts = [p for p in path.split("/") if p]
    if any(p in (".", "..") for p in parts):
        raise ValueError(f"relative segments are not allowed: {path!r}")
    return "/" + "/".join(parts)


def ancestors(path):
    """The path itself, then each parent, ending with '/' (most specific first)."""
    path = normalize(path)
    out = [path]
    while path != "/":
        path = path.rsplit("/", 1)[0] or "/"
        out.append(path)
    return out
