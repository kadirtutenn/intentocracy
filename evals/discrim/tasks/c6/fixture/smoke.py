"""Smoke test: buy 2 get 1 free on one line, and a coupon code."""
from pricing import Line, Cart, load_rules, price

rules = load_rules('[{"id": "b2g1", "type": "buy_x_get_y", "tag": "tea", "buy": 2, "get": 1},'
                   ' {"id": "vip", "type": "percent_off", "percent": 10, "tag": "mug", "code": "VIP"}]')
cart = Cart([Line("green", 300, 3, {"tea"})])
assert price(cart, rules).total == 600, price(cart, rules).to_dict()
cart = Cart([Line("mug", 1000, 1, {"mug"})])
assert price(cart, rules).total == 1000
r = price(cart, rules, codes=["vip"])
assert r.total == 900 and r.codes_used == ["VIP"], (r.to_dict(), r.codes_used)
print("smoke ok")
