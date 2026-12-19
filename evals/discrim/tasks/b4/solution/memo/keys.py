"""Turning call arguments into hashable cache keys."""


def _freeze(value):
    """Make a value hashable: lists/tuples become tuples, dicts and sets are sorted."""
    if isinstance(value, (list, tuple)):
        return ("seq", tuple(_freeze(v) for v in value))
    if isinstance(value, dict):
        return ("map", tuple(sorted((repr(k), _freeze(v)) for k, v in value.items())))
    if isinstance(value, (set, frozenset)):
        return ("set", tuple(sorted(repr(v) for v in value)))
    hash(value)
    return (type(value).__module__, type(value).__qualname__, value)


def make_key(args, kwargs):
    """Key for positional `args` (a tuple) and keyword `kwargs` (a dict)."""
    frozen_args = tuple(_freeze(a) for a in args)
    frozen_kwargs = tuple(sorted((name, _freeze(v)) for name, v in kwargs.items()))
    return (frozen_args, frozen_kwargs)
