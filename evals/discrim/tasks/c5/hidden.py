"""Hidden verdict for c5 (textedit grouped undo / replace_all)."""
import signal
import sys
import traceback

signal.alarm(30)
N = 0


def check(cond, msg):
    global N
    N += 1
    if not cond:
        print(f"FAIL [{N}]: {msg}")
        sys.exit(1)


def raises(exc, fn, *a, **kw):
    try:
        fn(*a, **kw)
    except exc:
        return True
    except Exception:
        return False
    return False


def main():
    from textedit import Buffer, Insert, Delete, History, Editor

    def state(h):
        return (h.buffer.text, len(h), h.can_undo, h.can_redo, h.undo_label(), h.redo_label(), h.dirty)

    # --- basic group --------------------------------------------------------
    h = History(Buffer("abc"))
    calls = []
    h.on_change(lambda: calls.append(1))
    with h.group("fmt"):
        h.execute(Insert(0, "X"))
        check(h.buffer.text == "Xabc", "commands inside a group apply immediately")
        h.execute(Delete(1, 1))
        h.execute(Insert(3, "!"))
    check(h.buffer.text == "Xbc!" and len(h) == 1, f"group is one entry: {h.buffer.text!r} len={len(h)}")
    check(len(calls) == 1, f"listeners called once per recorded group, got {len(calls)}")
    check(h.undo_label() == "fmt", f"undo_label {h.undo_label()!r}")
    check(h.undo() is True and h.buffer.text == "abc", f"one undo reverts the group: {h.buffer.text!r}")
    check(h.redo_label() == "fmt" and not h.can_undo, "redo_label after undo")
    check(h.redo() is True and h.buffer.text == "Xbc!", "one redo re-applies the group")
    check(h.undo() and h.redo() and h.undo() and h.buffer.text == "abc", "group undo/redo repeatable")
    check(History(Buffer()).undo_label() is None, "undo_label None on empty history")
    h2 = History(Buffer("q"))
    with h2.group():
        h2.execute(Insert(1, "w"))
    check(h2.undo_label() == "group", "default label is 'group'")

    # --- nested groups ----------------------------------------------------
    h = History(Buffer(""))
    with h.group("outer"):
        h.execute(Insert(0, "a\n"))
        with h.group("inner"):
            h.execute(Insert(2, "b\n"))
            with h.group("deeper"):
                h.execute(Insert(4, "c\n"))
        h.execute(Insert(6, "d"))
    check(len(h) == 1 and h.undo_label() == "outer", f"nested -> one entry with outer label ({len(h)}, {h.undo_label()})")
    h.undo()
    check(h.buffer.text == "" and not h.can_undo, "nested group undone in one step")

    # --- merging never crosses a group boundary ----------------------------
    ed = Editor("")
    ed.type("ab")
    with ed.history.group("g"):
        ed.type("c")
        ed.type("d")
    ed.type("e")
    check(ed.text == "abcde" and len(ed.history) == 3, f"3 entries expected, got {len(ed.history)}")
    ed.undo()
    check(ed.text == "abcd", f"typing after a group must not merge into it: {ed.text!r}")
    ed.undo()
    check(ed.text == "ab", f"group must not absorb into / be absorbed by earlier typing: {ed.text!r}")
    ed.undo()
    check(ed.text == "" and not ed.history.can_undo, "first typing entry intact")

    # --- empty groups -------------------------------------------------------
    h = History(Buffer("xy"))
    calls = []
    h.on_change(lambda: calls.append(1))
    h.execute(Insert(2, "1\n"))
    h.execute(Insert(0, "2\n"))
    h.mark_saved()
    h.undo()
    before, ncalls = state(h), len(calls)
    with h.group("empty"):
        with h.group("also empty"):
            pass
    check(state(h) == before and len(calls) == ncalls, f"empty group records nothing: {state(h)} vs {before}")
    check(h.can_redo and h.redo() and not h.dirty, "redo stack kept after empty group")

    # --- exception inside a group -------------------------------------------
    h = History(Buffer("base"), max_depth=5)
    calls = []
    h.on_change(lambda: calls.append(1))
    h.execute(Insert(4, "1\n"))
    h.execute(Insert(0, "2\n"))
    h.execute(Insert(0, "3\n"))
    h.mark_saved()
    h.undo()
    before, ncalls = state(h), len(calls)
    err = KeyError("boom")
    caught = None
    try:
        with h.group("bad"):
            h.execute(Insert(0, "zz"))
            h.execute(Delete(3, 2))
            with h.group("inner"):
                h.execute(Insert(1, "q\n"))
            raise err
    except KeyError as exc:
        caught = exc
    check(caught is err, "exception propagates unchanged")
    check(state(h) == before, f"history restored after exception: {state(h)} vs {before}")
    check(len(calls) == ncalls, "no listener call for a failed group")
    check(h.redo() and h.buffer.text == "3\n2\nbase1\n" and not h.dirty, f"history usable after failure: {h.buffer.text!r}")
    try:
        with h.group("bad2"):
            h.execute(Insert(0, "ok"))
            h.execute(Delete(999, 1))   # raises IndexError inside the group
    except IndexError:
        pass
    check(h.buffer.text == "3\n2\nbase1\n" and len(h) == 3 and h.undo_label() == "typing",
          f"failing command inside a group rolls back the group: {h.buffer.text!r}")

    # --- max_depth, redo clearing, dirty ------------------------------------
    h = History(Buffer(""), max_depth=3)
    for i in range(3):
        h.execute(Insert(0, f"{i}\n"))
    with h.group("five"):
        for i in range(5):
            h.execute(Insert(0, f"g{i}\n"))
    check(len(h) == 3, f"group counts once for max_depth: len={len(h)}")
    h.undo()
    h.undo()
    check(h.buffer.text == "1\n0\n", f"older entries survive a big group: {h.buffer.text!r}")
    check(h.undo() and h.buffer.text == "0\n" and not h.undo(), "oldest kept entry still undoable")
    for _ in range(3):
        h.redo()
    h.undo()
    check(h.can_redo, "sanity: redo available")
    with h.group("clear"):
        h.execute(Insert(0, "c\n"))
    check(not h.can_redo, "recording a group clears the redo stack")

    h = History(Buffer("t"))
    h.execute(Insert(1, "1\n"))
    h.mark_saved()
    with h.group("g"):
        h.execute(Insert(0, "a"))
    check(h.dirty, "dirty after group")
    h.undo()
    check(not h.dirty, "back at saved state after undoing the group")
    h.redo()
    h.mark_saved()
    check(not h.dirty, "saved at group")
    h.execute(Insert(0, "b"))
    check(h.dirty and len(h) == 3, "no merge into the saved group entry")
    h.undo()
    check(not h.dirty, "undo back to saved group")
    h.undo()
    with h.group("branch"):
        h.execute(Insert(0, "c\n"))
    h.undo()
    check(h.dirty, "saved state discarded by a new group stays lost")
    h2 = History(Buffer(""), max_depth=2)
    h2.mark_saved()
    h2.execute(Insert(0, "1\n"))
    with h2.group():
        h2.execute(Insert(0, "2\n"))
    with h2.group():
        h2.execute(Insert(0, "3\n"))
    h2.undo()
    h2.undo()
    check(h2.dirty and h2.buffer.text == "1\n", "base state dropped by max_depth stays dirty")

    # --- replace_all ----------------------------------------------------------
    ed = Editor("one fish two fish red fish")
    calls = []
    ed.history.on_change(lambda: calls.append(1))
    check(ed.replace_all("fish", "cat") == 3 and ed.text == "one cat two cat red cat", "replace_all basic")
    check(len(ed.history) == 1 and ed.history.undo_label() == "replace all" and len(calls) == 1,
          "replace_all is one entry, one notification")
    check(ed.cursor == len(ed.text), f"cursor at end follows text: {ed.cursor}")
    ed.undo()
    check(ed.text == "one fish two fish red fish", "undo replace_all")
    ed.redo()
    check(ed.text == "one cat two cat red cat", "redo replace_all")

    ed = Editor("aXbXc")
    ed.move(2)
    ed.replace_all("X", "YY")
    check(ed.text == "aYYbYYc" and ed.cursor == 3, f"cursor shifts for occurrences before it: {ed.cursor}")
    ed = Editor("hello world!")
    ed.move(8)
    ed.replace_all("world", "there")
    check(ed.text == "hello there!" and ed.cursor == 11, f"cursor inside occurrence -> end of replacement: {ed.cursor}")
    ed = Editor("a--b--c")
    ed.move(4)
    check(ed.replace_all("--", "") == 2 and ed.text == "abc" and ed.cursor == 2, f"empty replacement: {ed.text!r} {ed.cursor}")
    ed = Editor("ab ab")
    ed.move(3)
    ed.replace_all("ab", "abab")
    check(ed.text == "abab abab" and ed.cursor == 5, f"cursor right before an occurrence: {ed.cursor}")
    check(Editor("aaaa").replace_all("aa", "b") == 2 and Editor("aaa").replace_all("aa", "a") == 1, "non-overlapping count")
    ed = Editor("aba")
    ed.replace_all("a", "aa")
    check(ed.text == "aabaa", f"replacement containing old: {ed.text!r}")
    ed = Editor("xyz")
    ed.type("1")
    ed.undo()
    check(ed.replace_all("q", "r") == 0 and len(ed.history) == 0 and ed.history.can_redo, "no match records nothing")
    check(raises(ValueError, ed.replace_all, "", "x"), "empty old -> ValueError")
    ed = Editor("")
    ed.type("cat")
    ed.replace_all("t", "r")
    ed.undo()
    check(ed.text == "cat", f"replace_all does not merge with typing: {ed.text!r}")
    ed.undo()
    check(ed.text == "", "typing entry intact")

    # --- regressions ----------------------------------------------------------
    ed = Editor("")
    ed.type("a")
    ed.type("b")
    ed.backspace()
    ed.backspace()
    check(len(ed.history) == 2 and ed.text == "", "typing and backspace still coalesce")
    ed.undo()
    check(ed.text == "ab" and ed.cursor == 0, "undo of merged backspaces")
    print(f"OK {N} checks")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc(limit=3)
        print(f"FAIL after {N} checks: exception")
        sys.exit(1)
