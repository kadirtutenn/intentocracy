"""Build rules from configuration (JSON text or a list of dicts)."""
import json

from .rules import RULE_TYPES, ConfigError


def load_rules(config):
    if isinstance(config, str):
        try:
            config = json.loads(config)
        except ValueError as exc:
            raise ConfigError(f"[?] invalid JSON: {exc}") from None
    if not isinstance(config, list):
        raise ConfigError("[?] rule config must be a list")
    rules, seen = [], set()
    for cfg in config:
        if not isinstance(cfg, dict):
            raise ConfigError(f"[?] rule config entries must be objects, got {cfg!r}")
        rid = cfg.get("id", "?")
        cls = RULE_TYPES.get(cfg.get("type"))
        if cls is None:
            raise ConfigError(f"[{rid}] unknown rule type {cfg.get('type')!r}")
        rule = cls.from_config(cfg)
        if rule.id in seen:
            raise ConfigError(f"[{rule.id}] duplicate rule id")
        seen.add(rule.id)
        rules.append(rule)
    return rules
