# Bug report: `flow` order workflow misbehaves

The repository contains `flow`, an order state machine with business-rule guards and warehouse reservations (stdlib only).

Public API: `from flow import Order, Inventory, InsufficientStock, GuardError, InvalidTransition, TRANSITIONS, events_from, summary, timeline`.

- `Order(order_id, items, inventory, history=...)` with `state`, `can(event, actor)`, `fire(event, actor)`, `undo()`, `history()`. `items` maps SKU to quantity.
- `Inventory(stock)` with `available(sku)`, `reserved(sku)`, `reserve(sku, qty)`, `release(sku, qty)`, `restock(sku, qty)`.
- `timeline(order)` and `summary(orders)` are the views used by the order pages.

## Intended behaviour

- Transitions are defined in `flow.states.TRANSITIONS`. `fire` raises `InvalidTransition` for an event that is not possible in the current state, raises `GuardError` when a business rule forbids it, and otherwise records `(from_state, to_state, event, actor)` and returns the new state.
- Every order has its own history. `history()` returns the transitions oldest first. The optional `history` constructor argument restores an order from previously recorded transitions (its state is the `to_state` of the last one, or `"draft"` if empty); the order keeps its own copy, so firing events on it never changes the caller's list or any other order.
- Four-eyes rule: an order may not be approved by the person who submitted it most recently. If an order is rejected, reopened and resubmitted by someone else, the latest submitter is the one who may not approve.
- Stock rule: `ship` is only allowed if every line of the order is available (`inventory.available(sku) >= qty`). A successful `ship` reserves each line's quantity exactly once. A `ship` that fails reserves nothing at all, even if some lines were available.
- `can(event, actor)` answers whether `fire(event, actor)` would succeed right now and never changes anything (no reservations, no history).
- `undo()` reverts the most recent transition and returns the restored state. Undoing a `ship` releases its reservations. Transitions into a final state (`delivered`, `cancelled`) cannot be undone (`InvalidTransition`), and neither can anything on an order with no history.
- `timeline(order)` returns lines `"event: from -> to (actor)"`, newest first. It is only a view.

## What users see

1. A brand-new order already has the history of other orders and may not start in `draft`.
2. Ann submits, Bob rejects, Ann reopens, Carl resubmits: Ann is refused as approver, while Carl is allowed to approve his own submission.
3. Warehouse reservations are wrong: checking `can("ship", ...)` reserves stock; a successful ship after such a check reserves twice; a failed ship leaves some lines reserved.
4. After an order page has been rendered (it calls `timeline`), `undo()` reverts the wrong transition and `history()` comes back in the wrong order.

## Behaviour that must be preserved

- `summary(orders)` returns `{state: count}` for every known state (including zero counts).
- `events_from(state)` and `TRANSITIONS` are unchanged; `Inventory` keeps its behaviour (`reserve` raises `InsufficientStock` when short, `release` raises `ValueError` when releasing more than is reserved).
- `can` returns `False` (it does not raise) for impossible or forbidden events.

Do not rename public functions, methods or parameters, and do not change their order. Keep the package stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
