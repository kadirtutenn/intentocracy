"""Order state machine."""

from .guards import GUARDS, GuardError
from .states import TERMINAL, TRANSITIONS


class InvalidTransition(Exception):
    """The event is not possible from the current state."""


class Order:
    """An order moving through the workflow in flow.states.

    `history` restores an order from previously recorded transitions, each a
    (from_state, to_state, event, actor) tuple, oldest first.
    """

    def __init__(self, order_id, items, inventory, history=None):
        self.order_id = order_id
        self.items = dict(items)
        self.inventory = inventory
        self._history = [tuple(h) for h in history] if history else []
        self.state = self._history[-1][1] if self._history else "draft"

    def _target(self, event):
        try:
            return TRANSITIONS[(self.state, event)]
        except KeyError:
            raise InvalidTransition(
                "order %s: cannot %s while %s" % (self.order_id, event, self.state)
            ) from None

    def can(self, event, actor):
        """Would fire(event, actor) succeed right now?"""
        try:
            self._target(event)
            guard = GUARDS.get(event)
            if guard is not None:
                guard(self, actor)
        except (InvalidTransition, GuardError):
            return False
        return True

    def fire(self, event, actor):
        """Apply `event`. Returns the new state."""
        target = self._target(event)
        guard = GUARDS.get(event)
        if guard is not None:
            guard(self, actor)
        if event == "ship":
            for sku, qty in self.items.items():
                self.inventory.reserve(sku, qty)
        self._history.append((self.state, target, event, actor))
        self.state = target
        return target

    def undo(self):
        """Revert the most recent transition. Final states cannot be undone."""
        if not self._history:
            raise InvalidTransition("order %s: nothing to undo" % self.order_id)
        src, dst, event, _actor = self._history[-1]
        if dst in TERMINAL:
            raise InvalidTransition("order %s: %s is final" % (self.order_id, dst))
        self._history.pop()
        if event == "ship":
            for sku, qty in self.items.items():
                self.inventory.release(sku, qty)
        self.state = src
        return src

    def history(self):
        """Transitions so far as (from_state, to_state, event, actor), oldest first."""
        return list(self._history)
