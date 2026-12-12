"""Smoke test: one snapshot, one reload."""
from ledger import EventStore, Account

store = EventStore()
acc = Account("a1")
acc.open("ann")
acc.deposit(100)
acc.save(store)
acc.snapshot(store)
acc.deposit(5)
acc.save(store)

snap = store.latest_snapshot("a1")
assert snap is not None and snap[0] == 2, snap
again = Account.load(store, "a1")
assert again.balance == 105 and again.version == 3, (again.balance, again.version)
print("smoke ok")
