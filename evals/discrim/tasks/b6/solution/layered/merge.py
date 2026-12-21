"""Merging configuration layers."""

import copy


def deep_merge(base, override):
    """Return `base` updated with `override`.

    - nested dicts are merged key by key,
    - any other value (lists included) in `override` replaces the base value,
    - a value of None removes the key,
    - a key ending in "+" appends its list to the base list of the same name.
    """
    result = copy.deepcopy(base)
    for key, value in override.items():
        if key.endswith("+"):
            name = key[:-1]
            existing = result.setdefault(name, [])
            if not isinstance(existing, list) or not isinstance(value, list):
                raise TypeError("%r: '+' keys need a list on both sides" % name)
            existing.extend(copy.deepcopy(value))
            continue
        if value is None:
            result.pop(key, None)
        elif isinstance(value, dict) and isinstance(result.get(key), dict):
            result[key] = deep_merge(result[key], value)
        else:
            result[key] = copy.deepcopy(value)
    return result


def flatten(config, parent=""):
    """{"db": {"port": 1}} -> {"db.port": 1}"""
    flat = {}
    for key, value in config.items():
        path = "%s.%s" % (parent, key) if parent else str(key)
        if isinstance(value, dict) and value:
            flat.update(flatten(value, path))
        else:
            flat[path] = value
    return flat
