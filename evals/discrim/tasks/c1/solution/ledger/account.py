"""Account aggregate.

State is derived only by applying events in version order. Commands
validate against the current state, apply the new event locally and keep it
pending until save() appends it with optimistic concurrency.
"""
from .events import Opened, Deposited, Withdrawn, Closed


class AccountError(Exception):
    pass


class Account:
    def __init__(self, account_id):
        self.id = account_id
        self.owner = None
        self.overdraft_limit = 0
        self.balance = 0
        self.is_open = False
        self.close_reason = None
        self.version = 0          # version of the last stored event applied
        self._pending = []

    # ---- loading -----------------------------------------------------
    STATE_KEYS = ("owner", "overdraft_limit", "balance", "is_open", "close_reason")

    @classmethod
    def load(cls, store, account_id, use_snapshots=True):
        acc = cls(account_id)
        start = 1
        snap = store.latest_snapshot(account_id) if use_snapshots else None
        if snap is not None:
            version, state = snap
            for key in cls.STATE_KEYS:
                setattr(acc, key, state[key])
            acc.version = version
            start = version + 1
        for stored in store.read(account_id, start):
            acc._apply(stored.event)
            acc.version = stored.version
        return acc

    def snapshot(self, store):
        """Save the current state as a snapshot at self.version."""
        if self._pending:
            raise AccountError("save pending events before taking a snapshot")
        if self.version == 0:
            raise AccountError("account has no stored events")
        store.save_snapshot(self.id, self.version,
                            {key: getattr(self, key) for key in self.STATE_KEYS})

    # ---- event application ------------------------------------------
    def _apply(self, ev):
        if isinstance(ev, Opened):
            self.owner = ev.owner
            self.overdraft_limit = ev.overdraft_limit
            self.is_open = True
        elif isinstance(ev, Deposited):
            self.balance += ev.amount
        elif isinstance(ev, Withdrawn):
            self.balance -= ev.amount
        elif isinstance(ev, Closed):
            self.is_open = False
            self.close_reason = ev.reason
        else:
            raise AccountError(f"unexpected event {ev!r}")

    def _raise(self, ev):
        self._apply(ev)
        self._pending.append(ev)

    # ---- commands ----------------------------------------------------
    def open(self, owner, overdraft_limit=0):
        if self.is_open or self.version or self._pending:
            raise AccountError("account already exists")
        if overdraft_limit < 0:
            raise AccountError("overdraft_limit must be >= 0")
        self._raise(Opened(owner, overdraft_limit))

    def deposit(self, amount):
        self._require_open()
        if amount <= 0:
            raise AccountError("amount must be positive")
        self._raise(Deposited(amount))

    def withdraw(self, amount):
        self._require_open()
        if amount <= 0:
            raise AccountError("amount must be positive")
        if self.balance - amount < -self.overdraft_limit:
            raise AccountError("insufficient funds")
        self._raise(Withdrawn(amount))

    def close(self, reason=""):
        self._require_open()
        if self.balance != 0:
            raise AccountError("balance must be zero to close")
        self._raise(Closed(reason))

    def _require_open(self):
        if not self.is_open:
            raise AccountError("account is not open")

    @property
    def pending(self):
        return list(self._pending)

    def save(self, store):
        """Append pending events, expecting the stream to be at self.version."""
        if not self._pending:
            return self.version
        self.version = store.append(self.id, self._pending, expected_version=self.version)
        self._pending = []
        return self.version
