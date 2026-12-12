"""Discount rules.

A rule type is a class registered with @rule_type("name"). loader.py builds
rules from config dicts through RULE_TYPES only.

Config keys shared by every rule type are parsed by Rule.from_config():
    id        non-empty string (required)
    type      the registered name (required)
    priority  int, lower runs first (default 100)
    stackable bool (default true)
    code      optional coupon code, non-empty string (default None)
Each type parses its own keys in _parse(cfg). Any invalid or unknown key
raises ConfigError whose message starts with the rule id in brackets,
e.g. "[spring-sale] percent must be ...".

Engine protocol:
    rule.line_discounts(cart) -> {line_index: cents}
A rule may look at the whole cart but reports its discount per line, each
computed independently of other rules. Only positive amounts are reported.
"""
from .money import percent, pct_of

RULE_TYPES = {}


class ConfigError(ValueError):
    pass


def rule_type(name):
    def register(cls):
        if name in RULE_TYPES:
            raise ValueError(f"rule type {name!r} already registered")
        RULE_TYPES[name] = cls
        cls.type_name = name
        return cls
    return register


def _int(cfg, key, rid, minimum=None, default=None):
    value = cfg.get(key, default)
    if not isinstance(value, int) or isinstance(value, bool) or (minimum is not None and value < minimum):
        bound = f" >= {minimum}" if minimum is not None else ""
        raise ConfigError(f"[{rid}] {key} must be an int{bound}, got {value!r}")
    return value


class Rule:
    COMMON = ("id", "type", "priority", "stackable", "code")
    KEYS = ()          # type-specific keys, all others are rejected

    @classmethod
    def from_config(cls, cfg):
        rid = cfg.get("id")
        if not isinstance(rid, str) or not rid:
            raise ConfigError(f"[?] id must be a non-empty string, got {rid!r}")
        unknown = set(cfg) - set(cls.COMMON) - set(cls.KEYS)
        if unknown:
            raise ConfigError(f"[{rid}] unknown keys: {', '.join(sorted(unknown))}")
        self = cls.__new__(cls)
        self.id = rid
        self.priority = _int(cfg, "priority", rid, default=100)
        stackable = cfg.get("stackable", True)
        if not isinstance(stackable, bool):
            raise ConfigError(f"[{rid}] stackable must be true or false")
        self.stackable = stackable
        code = cfg.get("code")
        if "code" in cfg and (not isinstance(code, str) or not code):
            raise ConfigError(f"[{rid}] code must be a non-empty string, got {code!r}")
        self.code = code
        self._parse(cfg)
        return self

    def _parse(self, cfg):
        pass

    def line_discounts(self, cart):
        raise NotImplementedError

    def __repr__(self):
        return f"<{self.type_name} {self.id}>"


@rule_type("percent_off")
class PercentOff(Rule):
    """percent off every line carrying `tag` (every line if tag is omitted)."""
    KEYS = ("percent", "tag")

    def _parse(self, cfg):
        try:
            self.percent = percent(cfg.get("percent"))
        except ValueError as exc:
            raise ConfigError(f"[{self.id}] {exc}") from None
        self.tag = cfg.get("tag")
        if self.tag is not None and (not isinstance(self.tag, str) or not self.tag):
            raise ConfigError(f"[{self.id}] tag must be a non-empty string")

    def line_discounts(self, cart):
        out = {}
        for i, line in enumerate(cart.lines):
            if self.tag is None or self.tag in line.tags:
                cents = pct_of(line.gross, self.percent)
                if cents > 0:
                    out[i] = cents
        return out


@rule_type("fixed_off")
class FixedOff(Rule):
    """cents_per_unit off every unit of `sku`, never more than the line gross."""
    KEYS = ("sku", "cents_per_unit")

    def _parse(self, cfg):
        self.sku = cfg.get("sku")
        if not isinstance(self.sku, str) or not self.sku:
            raise ConfigError(f"[{self.id}] sku must be a non-empty string")
        self.cents_per_unit = _int(cfg, "cents_per_unit", self.id, minimum=1)

    def line_discounts(self, cart):
        out = {}
        for i, line in enumerate(cart.lines):
            if line.sku == self.sku:
                cents = min(self.cents_per_unit * line.qty, line.gross)
                if cents > 0:
                    out[i] = cents
        return out


@rule_type("buy_x_get_y")
class BuyXGetY(Rule):
    """In every complete group of buy+get tagged units (most expensive first,
    ties by line position) the last `get` units are free."""
    KEYS = ("tag", "buy", "get")

    def _parse(self, cfg):
        self.tag = cfg.get("tag")
        if not isinstance(self.tag, str) or not self.tag:
            raise ConfigError(f"[{self.id}] tag must be a non-empty string")
        self.buy = _int(cfg, "buy", self.id, minimum=1)
        self.get = _int(cfg, "get", self.id, minimum=1)

    def _free_before(self, n):
        """Free units among the first n positions of the unit sequence."""
        size = self.buy + self.get
        return (n // size) * self.get + max(0, n % size - self.buy)

    def line_discounts(self, cart):
        eligible = sorted((i for i, line in enumerate(cart.lines) if self.tag in line.tags),
                          key=lambda i: (-cart.lines[i].unit_cents, i))
        total = sum(cart.lines[i].qty for i in eligible)
        size = self.buy + self.get
        end_full = (total // size) * size          # units after this are in an incomplete group
        out, start = {}, 0
        for i in eligible:
            line = cart.lines[i]
            lo, hi = min(start, end_full), min(start + line.qty, end_full)
            cents = (self._free_before(hi) - self._free_before(lo)) * line.unit_cents
            if cents > 0:
                out[i] = cents
            start += line.qty
        return out
