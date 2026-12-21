"""Domain events and the event type registry.

Every event type is a frozen dataclass registered under a stable name with
@event(name). The name, not the class, is what persistence writes to disk,
so a name must never change once released.
"""
from dataclasses import dataclass, asdict, fields

EVENT_TYPES = {}


def event(name):
    def register(cls):
        if name in EVENT_TYPES:
            raise ValueError(f"duplicate event type {name!r}")
        EVENT_TYPES[name] = cls
        cls.type_name = name
        return cls
    return register


@event("opened")
@dataclass(frozen=True)
class Opened:
    owner: str
    overdraft_limit: int = 0


@event("deposited")
@dataclass(frozen=True)
class Deposited:
    amount: int


@event("withdrawn")
@dataclass(frozen=True)
class Withdrawn:
    amount: int


@event("closed")
@dataclass(frozen=True)
class Closed:
    reason: str = ""


def to_record(ev):
    """Event -> {"type": name, "data": {...}} (JSON-compatible)."""
    return {"type": ev.type_name, "data": asdict(ev)}


def from_record(rec):
    """Inverse of to_record. Unknown fields are ignored for forward compatibility."""
    try:
        cls = EVENT_TYPES[rec["type"]]
    except KeyError:
        raise ValueError(f"unknown event type {rec.get('type')!r}") from None
    names = {f.name for f in fields(cls)}
    data = {k: v for k, v in rec["data"].items() if k in names}
    return cls(**data)
