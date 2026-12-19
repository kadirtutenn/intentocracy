"""Type checking of a loaded configuration."""


class ConfigError(ValueError):
    """The configuration does not satisfy the schema."""


def get_path(config, dotted):
    node = config
    for part in dotted.split("."):
        if not isinstance(node, dict) or part not in node:
            raise KeyError(dotted)
        node = node[part]
    return node


def _matches(value, expected):
    if isinstance(value, bool) and expected is not bool:
        return False
    if expected is float:
        return isinstance(value, (int, float))
    return isinstance(value, expected)


def validate(config, schema):
    """Check `config` against {dotted.path: type}. Raises ConfigError listing every problem."""
    errors = []
    for path, expected in sorted(schema.items()):
        try:
            value = get_path(config, path)
        except KeyError:
            errors.append("%s: missing" % path)
            continue
        if not _matches(value, expected):
            errors.append(
                "%s: expected %s, got %s" % (path, expected.__name__, type(value).__name__)
            )
    if errors:
        raise ConfigError("; ".join(errors))
    return config
