import copy
import os
import signal
import sys


def _timeout(*_):
    print("FAIL: timeout")
    os._exit(2)


signal.signal(signal.SIGALRM, _timeout)
signal.alarm(20)

FAILS = []
COUNT = [0]


def ck(name, fn):
    COUNT[0] += 1
    try:
        ok = fn()
    except Exception as e:
        ok = False
        name += " (raised %s: %s)" % (type(e).__name__, e)
    if ok is not True:
        FAILS.append(name)


def raises(exc, fn, *a, **k):
    try:
        fn(*a, **k)
    except exc:
        return True
    except Exception:
        return False
    return False


def same(value, expected):
    return type(value) is type(expected) and value == expected


def main():
    from layered import (load, load_json_layers, deep_merge, flatten, coerce, env_overrides,
                         validate, get_path, ConfigError, describe)

    # 1. prefix
    env = {"APPDATA": "C:\\x", "APPLE__X": "1", "APP__DB__MAX_CONN": "5", "PATH": "/bin", "APP_Y": "2"}
    ck("only APP__ variables", lambda: env_overrides(env) == [(("db", "max_conn"), 5)])
    ck("custom prefix", lambda: env_overrides({"SVC__A__B": "x", "SVCX__A": "y", "APP__A": "z"}, "SVC")
       == [(("a", "b"), "x")])
    ck("load ignores APPDATA", lambda: load({}, environ=env) == {"db": {"max_conn": 5}})

    # 2. coercion
    table = [("42", 42), ("-7", -7), ("007", 7), ("1.5", 1.5), ("-0.25", -0.25), ("true", True),
             ("FALSE", False), ("True", True), ("nan", "nan"), ("inf", "inf"), ("1e3", "1e3"),
             ("1_000", "1_000"), ("+5", "+5"), (" 42", " 42"), ("", ""), ("1.", "1."), ("abc", "abc")]
    for text, want in table:
        ck("coerce(%r)" % text, lambda t=text, w=want: same(coerce(t), w))

    # 3. aliasing
    DEFAULTS = {"db": {"host": "localhost", "port": 5432}, "plugins": ["core"], "debug": False}
    LAYER = {"db": {"pool": {"size": 5}}, "plugins+": ["auth"], "tags": ["a"]}
    snap_d, snap_l = copy.deepcopy(DEFAULTS), copy.deepcopy(LAYER)
    c1 = load(DEFAULTS, [LAYER], environ={"APP__DB__HOST": "tenant1", "APP__DB__POOL__SIZE": "9"})
    c2 = load(DEFAULTS, [LAYER], environ={})
    ck("tenant 1 sees override", lambda: c1["db"]["host"] == "tenant1" and c1["db"]["pool"]["size"] == 9)
    ck("tenant 2 unaffected", lambda: c2["db"]["host"] == "localhost" and c2["db"]["pool"]["size"] == 5)
    ck("plus append once", lambda: c1["plugins"] == ["core", "auth"] and c2["plugins"] == ["core", "auth"])
    ck("defaults untouched", lambda: DEFAULTS == snap_d)
    ck("layer untouched", lambda: LAYER == snap_l)
    c2["db"]["host"] = "mutated"
    c2["plugins"].append("x")
    c2["tags"].append("b")
    c2["db"]["pool"]["size"] = 0
    c3 = load(DEFAULTS, [LAYER])
    ck("mutating result is isolated", lambda: DEFAULTS == snap_d and LAYER == snap_l
       and c3["db"] == {"host": "localhost", "port": 5432, "pool": {"size": 5}}
       and c3["plugins"] == ["core", "auth"] and c3["tags"] == ["a"])
    n1 = load(DEFAULTS, environ={"APP__DB__PORT": "6000", "APP__DEBUG": "true"})
    n2 = load(DEFAULTS)
    ck("no-layer load with env", lambda: n1["db"]["port"] == 6000 and n1["debug"] is True)
    ck("no-layer load isolated", lambda: n2["db"]["port"] == 5432 and n2["debug"] is False and DEFAULTS == snap_d)
    n2["plugins"].append("z")
    ck("no-layer result isolated", lambda: DEFAULTS == snap_d)
    a, b = {"x": {"y": [1]}}, {"x": {"z": 2}, "l+": [3]}
    sa, sb = copy.deepcopy(a), copy.deepcopy(b)
    m = deep_merge(a, b)
    m["x"]["y"].append(9)
    ck("deep_merge leaves arguments", lambda: a == sa and b == sb)

    # 4. deep_merge semantics
    base = {"a": {"b": 1, "c": 2}, "l": [1, 2], "gone": 1, "p": ["x"]}
    over = {"a": {"c": 3, "d": 4}, "l": [9], "gone": None, "p+": ["y"], "q+": ["z"]}
    ck("deep_merge semantics", lambda: deep_merge(base, over)
       == {"a": {"b": 1, "c": 3, "d": 4}, "l": [9], "p": ["x", "y"], "q": ["z"]})

    # 5. schema
    schema = {"db.port": int, "ratio": float, "debug": bool, "db.host": str}
    good = {"db": {"port": 1, "host": "h"}, "ratio": 2, "debug": False}
    ck("valid config returned", lambda: validate(good, schema) is good)
    ck("float accepts float", lambda: validate({"db": {"port": 1, "host": "h"}, "ratio": 0.5, "debug": True}, schema) is not None)
    ck("bool rejected for int", lambda: raises(ConfigError, validate, {"db": {"port": True, "host": "h"}, "ratio": 1.0, "debug": True}, schema))
    ck("bool rejected for float", lambda: raises(ConfigError, validate, {"db": {"port": 1, "host": "h"}, "ratio": False, "debug": True}, schema))
    ck("env true port rejected", lambda: raises(ConfigError, load, {"db": {"port": 1, "host": "h"}, "ratio": 1.0, "debug": False},
                                                environ={"APP__DB__PORT": "true"}, schema=schema))
    try:
        validate({"db": {"port": "x"}, "ratio": 1, "debug": 1}, schema)
        msg = ""
    except ConfigError as e:
        msg = str(e)
    ck("error names every path", lambda: all(p in msg for p in ["db.port", "db.host", "debug"]) and "ratio" not in msg)
    ck("ConfigError is ValueError", lambda: issubclass(ConfigError, ValueError))

    # 6. regressions
    ck("describe", lambda: describe({"db": {"password": "x", "port": 1}, "name": "n", "api_key": 3})
       == "api_key = ***\ndb.password = ***\ndb.port = 1\nname = 'n'")
    ck("flatten", lambda: flatten({"a": {"b": 1, "c": {}}, "d": 2}) == {"a.b": 1, "a.c": {}, "d": 2})
    ck("get_path", lambda: get_path({"a": {"b": 3}}, "a.b") == 3 and raises(KeyError, get_path, {"a": 1}, "a.b"))
    ck("load_json_layers", lambda: load_json_layers(['{"a": 1}', "  ", '{"b": 2}']) == [{"a": 1}, {"b": 2}])
    ck("load_json_layers rejects list", lambda: raises(ValueError, load_json_layers, ["[1]"]))


try:
    main()
except Exception as e:
    print("FAIL: crashed: %s: %s" % (type(e).__name__, e))
    sys.exit(1)
if FAILS:
    print("FAIL: %d of %d checks failed" % (len(FAILS), COUNT[0]))
    for f in FAILS:
        print("  -", f)
    sys.exit(1)
print("PASS: %d checks" % COUNT[0])
