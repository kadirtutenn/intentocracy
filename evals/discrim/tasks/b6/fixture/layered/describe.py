"""Human readable dump of an effective configuration."""

from .merge import flatten

SECRET_MARKERS = ("password", "secret", "token", "key")


def is_secret(path):
    leaf = path.rsplit(".", 1)[-1].lower()
    return any(marker in leaf for marker in SECRET_MARKERS)


def describe(config):
    """Sorted "path = value" lines; values of secret-looking keys are masked."""
    lines = []
    for path, value in sorted(flatten(config).items()):
        shown = "***" if is_secret(path) else repr(value)
        lines.append("%s = %s" % (path, shown))
    return "\n".join(lines)
