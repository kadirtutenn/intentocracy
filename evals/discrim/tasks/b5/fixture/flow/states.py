"""The order workflow: (state, event) -> next state."""

TRANSITIONS = {
    ("draft", "submit"): "submitted",
    ("draft", "cancel"): "cancelled",
    ("submitted", "approve"): "approved",
    ("submitted", "reject"): "rejected",
    ("submitted", "cancel"): "cancelled",
    ("rejected", "reopen"): "draft",
    ("approved", "ship"): "shipped",
    ("approved", "cancel"): "cancelled",
    ("shipped", "deliver"): "delivered",
}

TERMINAL = frozenset({"delivered", "cancelled"})

STATES = frozenset({"draft"} | set(TRANSITIONS.values()))


def events_from(state):
    """Events that are structurally possible from `state`, sorted."""
    return sorted(event for (src, event) in TRANSITIONS if src == state)
