# Bug report: `layered` configuration loader leaks and corrupts settings

The repository contains `layered`, a configuration loader (stdlib only). A configuration is built from a defaults dict, zero or more layer dicts (for example parsed from JSON files) and environment variable overrides, then optionally type-checked.

Public API: `from layered import load, load_json_layers, deep_merge, flatten, coerce, env_overrides, apply_overrides, validate, get_path, ConfigError, describe`.
Main entry point: `load(defaults, layers=(), environ=None, prefix="APP", schema=None)`.

## Intended behaviour

- Precedence, lowest first: `defaults`, each layer in order, then the environment.
- `deep_merge(base, override)`: nested dicts are merged key by key; any other value (lists included) replaces the base value; a value of `None` removes the key; a key ending in `+` (for example `"plugins+"`) appends its list to the base list of the same name (creating it if absent).
- Environment: only variables whose name starts with the prefix followed by a double underscore (`APP__` for the default prefix) are used. The rest of the name is split on `__` into a lower-cased path: `APP__DB__MAX_CONN=5` sets `config["db"]["max_conn"] = 5`. `env_overrides(environ, prefix)` returns the sorted `(path_tuple, value)` pairs.
- `coerce(text)` converts environment strings: `true` / `false` in any letter case become `bool`; text matching an optional `-` followed by digits only becomes `int` (`"42"`, `"-7"`, `"007"` -> 7); an optional `-`, digits, a dot and digits becomes `float` (`"1.5"`, `"-0.25"`); everything else is returned unchanged as a string (for example `"nan"`, `"inf"`, `"1e3"`, `"1_000"`, `"+5"`, `" 42"`, `""`).
- `validate(config, schema)` checks `{dotted.path: type}` and raises `ConfigError` (a `ValueError`) naming every missing or mistyped path. A `float` field also accepts an `int`. A `bool` is never accepted for an `int` or `float` field.
- `load` and `deep_merge` never modify their arguments, and the returned configuration shares no mutable objects (dicts, lists) with `defaults` or the layers: mutating the result, or loading again with other environment values, must never change the defaults or layers or any later result.

## What users see

1. Unrelated environment variables leak into the configuration: on Windows `APPDATA=C:\...` shows up as `config["data"]`; `APPLE__X` is picked up as well.
2. A service that calls `load(DEFAULTS, ..., environ=os.environ)` for several tenants sees one tenant's environment overrides in the next tenant's configuration, and the module-level `DEFAULTS` dict changes over time. Lists built with `"plugins+"` keep growing every time the configuration is loaded.
3. `APP__RATIO=nan`, `APP__LEVEL=1e3` and `APP__ID=1_000` are turned into numbers; `APP__OFFSET=+5` becomes 5.
4. `APP__DB__PORT=true` passes validation for an `int` port.

## Behaviour that must be preserved

- `deep_merge` semantics above (nested merge, list replacement, `None` removal, `+` append).
- `flatten(config)` and `get_path(config, dotted)` are unchanged; `load_json_layers(texts)` still skips empty documents and rejects JSON that is not an object with `ValueError`.
- `describe(config)` returns sorted `path = repr(value)` lines and masks the values of keys whose last segment contains `password`, `secret`, `token` or `key` as `***`.
- `validate` returns the config when it is valid; `str` and `bool` fields keep working.

Do not rename public functions, methods or parameters, and do not change their order. Keep the package stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
