"""Loading a configuration from defaults, layers and the environment."""

import copy
import json

from .env import apply_overrides, env_overrides
from .merge import deep_merge
from .schema import validate


def load(defaults, layers=(), environ=None, prefix="APP", schema=None):
    """Build the effective configuration.

    Order of precedence (lowest first): `defaults`, each dict in `layers`,
    then environment overrides from `environ`. If `schema` is given the
    result is validated.
    """
    config = copy.deepcopy(defaults)
    for layer in layers:
        config = deep_merge(config, layer)
    if environ:
        apply_overrides(config, env_overrides(environ, prefix))
    if schema:
        validate(config, schema)
    return config


def load_json_layers(texts):
    """Parse JSON documents into layer dicts, skipping empty documents."""
    layers = []
    for i, text in enumerate(texts):
        if not text.strip():
            continue
        data = json.loads(text)
        if not isinstance(data, dict):
            raise ValueError("layer %d is not a JSON object" % i)
        layers.append(data)
    return layers
