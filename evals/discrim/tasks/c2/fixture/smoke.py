"""Smoke test: one tagged note survives a dumps/loads round trip."""
from notebook import Note, Notebook, dumps, loads

nb = Notebook("work", [Note("n1", "Plan", "ship it", created_at="2024-01-02T03:04:05Z", tags=("Q1",))])
text = dumps(nb)
assert text.startswith("NBK/3 "), text[:20]
back = loads(text)
assert back == nb
assert back.get("n1").tags == ("q1",), back.get("n1").tags
assert back.get("n1").created_at == "2024-01-02T03:04:05Z"
print("smoke ok")
