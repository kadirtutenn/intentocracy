"""Smoke test: replace_all is one undo step."""
from textedit import Editor

ed = Editor("one fish two fish")
assert ed.replace_all("fish", "cat") == 2
assert ed.text == "one cat two cat", ed.text
assert ed.history.undo_label() == "replace all", ed.history.undo_label()
ed.undo()
assert ed.text == "one fish two fish", ed.text
ed.redo()
assert ed.text == "one cat two cat", ed.text
print("smoke ok")
