"""Hidden verdict for c6 (pricing buy_x_get_y + coupon codes)."""
import json
import os
import random
import signal
import sys
import time
import traceback


def _timeout(signum, frame):
    print(f"FAIL: timeout after {N} checks (too slow or hanging)")
    sys.stdout.flush()
    os._exit(1)


signal.signal(signal.SIGALRM, _timeout)
signal.alarm(30)
N = 0


def check(cond, msg):
    global N
    N += 1
    if not cond:
        print(f"FAIL [{N}]: {msg}")
        sys.exit(1)


def config_error(load, cfg, rid):
    from pricing import ConfigError
    try:
        load(cfg)
    except ConfigError as exc:
        return str(exc).startswith(f"[{rid}]")
    except Exception:
        return False
    return False


# produced by the original code
OLD_CFG = '[{"id":"spring","type":"percent_off","percent":"12.5","tag":"garden"},\n{"id":"rake5","type":"fixed_off","sku":"rake","cents_per_unit":500,"priority":10},\n{"id":"half","type":"percent_off","percent":50,"stackable":false,"tag":"clearance"},\n{"id":"all10","type":"percent_off","percent":10}]'
OLD_DICT = {'lines': [{'sku': 'rake', 'qty': 3, 'gross': 5997, 'adjustments': [['rake5', 1500], ['spring', 750], ['all10', 600]], 'total': 3147}, {'sku': 'seeds', 'qty': 1, 'gross': 1005, 'adjustments': [['spring', 126], ['all10', 100]], 'total': 779}, {'sku': 'pot', 'qty': 2, 'gross': 1600, 'adjustments': [['half', 800]], 'total': 800}, {'sku': 'glove', 'qty': 4, 'gross': 1000, 'adjustments': [['half', 500]], 'total': 500}, {'sku': 'hose', 'qty': 1, 'gross': 300, 'adjustments': [['spring', 38], ['all10', 30]], 'total': 232}], 'subtotal': 9902, 'discount': 4444, 'total': 5458}
OLD_RENDER = 'rake x3  59.97\n    rake5  -15.00\n    spring  -7.50\n    all10  -6.00\nseeds x1  10.05\n    spring  -1.26\n    all10  -1.00\npot x2  16.00\n    half  -8.00\nglove x4  10.00\n    half  -5.00\nhose x1  3.00\n    spring  -0.38\n    all10  -0.30\nsubtotal  99.02\ndiscount  -44.44\ntotal     54.58'


def brute_bxgy(lines, tag, buy, get):
    """Per-unit reference straight from the definition (small carts only)."""
    units = [(-ln.unit_cents, i) for i, ln in enumerate(lines) if tag in ln.tags for _ in range(ln.qty)]
    units.sort()
    size = buy + get
    out = {}
    for start in range(0, len(units) - size + 1, size):
        for neg, i in units[start + buy:start + size]:
            out[i] = out.get(i, 0) - neg
    return {i: c for i, c in out.items() if c > 0}


def adj(receipt):
    return [[(a.rule_id, a.cents) for a in r.adjustments] for r in receipt.lines]


def main():
    from pricing import Line, Cart, load_rules, price, RULE_TYPES

    def L(cfgs):
        return load_rules(json.dumps(cfgs))

    def B(rid="b", **kw):
        cfg = {"id": rid, "type": "buy_x_get_y", "tag": "tea", "buy": 2, "get": 1}
        cfg.update(kw)
        return cfg

    # --- regression -----------------------------------------------------------
    old_rules = load_rules(OLD_CFG)
    cart = Cart([Line("rake", 1999, 3, {"garden"}), Line("seeds", 1005, 1, {"garden"}),
                 Line("pot", 800, 2, {"garden", "clearance"}), Line("glove", 250, 4, {"clearance"}),
                 Line("hose", 300, 1, {"garden"})])
    r = price(cart, old_rules)
    check(r.to_dict() == OLD_DICT, f"existing receipt changed: {r.to_dict()}")
    check(r.render() == OLD_RENDER, "existing render changed")
    check(r.codes_used == [], "codes_used empty without codes")

    # --- config ---------------------------------------------------------------
    check("buy_x_get_y" in RULE_TYPES, "registered in RULE_TYPES")
    rule = L([B(priority=7, stackable=False, code="Tea")])[0]
    check((rule.id, rule.priority, rule.stackable, rule.tag, rule.buy, rule.get, rule.code) ==
          ("b", 7, False, "tea", 2, 1, "Tea"), "buy_x_get_y attributes")
    check(config_error(L, [{"id": "x", "type": "buy_x_get_y", "buy": 2, "get": 1}], "x"), "missing tag")
    check(config_error(L, [B("x", buy=0)], "x") and config_error(L, [B("x", get=True)], "x")
          and config_error(L, [B("x", buy="2")], "x") and config_error(L, [B("x", tag="")], "x"), "bad buy/get/tag")
    check(config_error(L, [{"id": "x", "type": "buy_x_get_y", "tag": "t", "buy": 1}], "x"), "missing get")
    check(config_error(L, [B("x", free=1)], "x"), "unknown key rejected")
    check(config_error(L, [B("x", priority="high")], "x") and config_error(L, [B("x", stackable="no")], "x"),
          "shared keys validated for the new type")
    check(config_error(L, [{"id": "p", "type": "percent_off", "percent": 5, "code": ""}], "p")
          and config_error(L, [{"id": "f", "type": "fixed_off", "sku": "s", "cents_per_unit": 1, "code": 5}], "f")
          and config_error(L, [B("x", code=None)], "x"), "code must be a non-empty string")
    check(L([{"id": "p", "type": "percent_off", "percent": 5}])[0].code is None, "code defaults to None")

    # --- semantics ------------------------------------------------------------
    lines = [Line("A", 500, 1, {"tea"}), Line("B", 300, 4, {"tea"}), Line("C", 500, 2, {"tea"}),
             Line("D", 999, 1, {"cake"})]
    r = price(Cart(lines), L([B()]))
    check(adj(r) == [[], [("b", 300)], [("b", 500)], []], f"cross-line groups: {adj(r)}")
    r = price(Cart([Line("x", 100, 1, {"tea"}), Line("y", 100, 1, {"tea"})]), L([B()]))
    check(r.discount == 0, "incomplete group gets nothing")
    r = price(Cart([Line("x", 100, 7, {"tea"})]), L([B(buy=1, get=2)]))
    check(r.discount == 400, f"get > 1: {r.discount}")
    r = price(Cart([Line("P", 100, 1, {"tea"}), Line("Q", 200, 1, {"tea"}), Line("R", 100, 1, {"tea"})]),
              L([B(buy=1, get=1)]))
    check(adj(r) == [[("b", 100)], [], []], f"equal prices ordered by line position: {adj(r)}")

    rng = random.Random(99)
    bad = None
    for trial in range(400):
        ls = []
        for i in range(rng.randint(1, 6)):
            tags = {"tea"} if rng.random() < 0.8 else {"other"}
            ls.append(Line(f"s{i}", rng.choice([0, 50, 100, 120, 300]), rng.randint(1, 9), tags))
        buy, get = rng.randint(1, 4), rng.randint(1, 3)
        got = L([B(buy=buy, get=get)])[0].line_discounts(Cart(ls))
        want = brute_bxgy(ls, "tea", buy, get)
        if got != want:
            bad = (ls, buy, get, got, want)
            break
    check(bad is None, f"random carts differ from the definition: {bad}")

    # engine combination rules apply to the new type
    line = [Line("B", 300, 4, {"tea"})]
    rules = L([B(stackable=False), {"id": "p10", "type": "percent_off", "percent": 10}])
    check(adj(price(Cart(line), rules)) == [[("b", 300)]], "non-stackable b wins over smaller stack")
    rules = L([B(stackable=False), {"id": "p50", "type": "percent_off", "percent": 50}])
    check(adj(price(Cart(line), rules)) == [[("p50", 600)]], "larger stack wins over non-stackable b")
    rules = L([B(priority=2), {"id": "fx", "type": "fixed_off", "sku": "T", "cents_per_unit": 90, "priority": 1}])
    check(adj(price(Cart([Line("T", 100, 3, {"tea"})]), rules)) == [[("fx", 270), ("b", 30)]],
          "priority order and cap reduce the last adjustment")

    # --- coupon codes ---------------------------------------------------------
    rules = L([{"id": "vip", "type": "percent_off", "percent": 20, "code": "Vip"}, B(code="TEA3")])
    cart = Cart([Line("mug", 1000, 1, {"mug"}), Line("t", 300, 3, {"tea"})])
    check(price(cart, rules).total == 1900 and price(cart, rules).codes_used == [], "coded rules off by default")
    r = price(cart, rules, codes=["vIP"])
    check(r.total == 1520 and r.codes_used == ["VIP"], f"case-insensitive code: {r.total} {r.codes_used}")
    r = price(cart, rules, codes=("tea3", "VIP", "nope"))
    check(r.total == 1220 and r.codes_used == ["TEA3", "VIP"], f"two codes: {r.total} {r.codes_used}")
    rules = L([{"id": "a", "type": "percent_off", "percent": 50, "stackable": False, "code": "half"},
               {"id": "b2", "type": "percent_off", "percent": 50, "stackable": False},
               {"id": "c", "type": "percent_off", "percent": 10}])
    r = price(Cart([Line("x", 1000, 1)]), rules, codes=["HALF"])
    check(adj(r) == [[("a", 500)]] and r.codes_used == ["HALF"], "coded rule present takes part in ties")
    r = price(Cart([Line("x", 1000, 1)]), rules)
    check(adj(r) == [[("b2", 500)]], f"absent coded rule behaves as if not in the list: {adj(r)}")
    rules = L([{"id": "small", "type": "percent_off", "percent": 5, "stackable": False, "code": "s"},
               {"id": "big", "type": "percent_off", "percent": 30}])
    r = price(Cart([Line("x", 1000, 1)]), rules, codes=["S"])
    check(adj(r) == [[("big", 300)]] and r.codes_used == [], "code of a losing rule is not used")
    rules = L([{"id": "f1", "type": "fixed_off", "sku": "x", "cents_per_unit": 1000, "priority": 1},
               {"id": "f2", "type": "fixed_off", "sku": "x", "cents_per_unit": 5, "priority": 2, "code": "late"}])
    r = price(Cart([Line("x", 1000, 1)]), rules, codes=["LATE"])
    check(adj(r) == [[("f1", 1000)]] and r.codes_used == [], "code of a rule capped to zero is not used")
    rules = L([{"id": "u1", "type": "percent_off", "percent": 5, "code": "dup"},
               {"id": "u2", "type": "percent_off", "percent": 5, "code": "DUP"}])
    check(price(Cart([Line("x", 1000, 1)]), rules, codes=["Dup"]).codes_used == ["DUP"], "codes_used unique")

    # --- performance ----------------------------------------------------------
    big = Cart([Line(f"s{i}", 100 + (i * 37) % 11, 20000, {"tea"}) for i in range(300)])
    rules = L([B(), {"id": "p", "type": "percent_off", "percent": 3, "tag": "tea"}])
    t0 = time.perf_counter()
    r = price(big, rules)
    dt = time.perf_counter() - t0
    check(dt < 1.5, f"6,000,000 units took {dt:.2f}s (limit 1.5s)")
    # every 3rd unit of the price-sorted sequence is free: 2,000,000 free units
    prices = sorted((ln.unit_cents for ln in big.lines), reverse=True)
    free = 0
    pos = 0
    for p in prices:   # each line holds 20,000 units; count free positions arithmetically
        lo, hi = pos, pos + 20000
        free += (hi // 3 - lo // 3) * p
        pos = hi
    got = sum(a.cents for ln in r.lines for a in ln.adjustments if a.rule_id == "b")
    check(got == free, f"large cart discount {got} != {free}")
    print(f"OK {N} checks (large cart {dt:.3f}s)")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc(limit=3)
        print(f"FAIL after {N} checks: exception")
        sys.exit(1)
