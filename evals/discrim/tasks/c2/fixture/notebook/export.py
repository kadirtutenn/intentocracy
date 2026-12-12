"""Markdown export."""
import time


def to_markdown(notebook):
    out = [f"# {notebook.name}", ""]
    for note in sorted(notebook.notes, key=lambda n: (not n.pinned, n.created, n.id)):
        day = time.strftime("%Y-%m-%d", time.gmtime(note.created))
        mark = " (pinned)" if note.pinned else ""
        out.append(f"## {note.title}{mark}")
        out.append(f"_{day}_")
        out.append("")
        if note.body:
            out.append(note.body)
            out.append("")
    return "\n".join(out).rstrip("\n") + "\n"
