# `textedit`: grouped undo and replace-all

The repository contains `textedit/`, a text buffer with undo/redo:
`buffer.py`, `commands.py` (`Insert`, `Delete` and the merge protocol),
`history.py` (`History`) and `session.py` (`Editor`). Read the docstring of
`history.py` first: its six rules are requirements of this task and must keep
holding.

Add the following.

1. `History.group(label="group")`, a context manager. Commands passed to
   `execute()` inside the `with` block are applied to the buffer immediately,
   but together they form a single undo entry: one `undo()` reverts all of
   them (newest first) and one `redo()` re-applies all of them (in their
   original order). While the entry is the newest one, `undo_label()` returns
   the group's label (and `redo_label()` once it has been undone).
2. Nested `group()` blocks become part of the outermost group: the whole
   thing is a single entry with the outermost label.
3. A group in which no command was executed records nothing: the undo and
   redo stacks, `dirty` and `len(history)` are unchanged and no listener is
   called.
4. If the body of the outermost group raises, every command already executed
   in the group (including in nested groups) is reverted, newest first, the
   history is exactly as it was before the `with` statement (undo and redo
   stacks, labels, `dirty`, `len(history)`), no listener is called, and the
   exception propagates unchanged.
5. A non-empty group is recorded as one entry under the rules of `history.py`:
   it counts as one entry for `max_depth` (commands inside a group never cause
   older entries to be dropped on their own), recording it clears the redo
   stack, `dirty` follows rule 4, listeners are called once when the group is
   recorded (not for the individual commands inside it), and merging never
   crosses a group boundary in either direction: no command executed inside a
   group merges into an entry recorded before the group, and no command
   executed after a group merges into the group.
6. `Editor.replace_all(old, new)` replaces every non-overlapping occurrence of
   `old` (found scanning left to right, like `Buffer.find_all`) with `new` and
   returns the number of replacements. All replacements form one undo entry
   labelled `"replace all"`. With no occurrence it returns 0 and records
   nothing. An empty `old` raises `ValueError`; `new` may be empty. The cursor
   keeps pointing at the same text: it shifts by `len(new) - len(old)` for
   every occurrence that ends at or before it; if it was strictly inside an
   occurrence it moves to the end of that occurrence's replacement.

`Editor.type`, `backspace`, `undo`, `redo`, `save` and the existing `History`
API keep their current behaviour.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
