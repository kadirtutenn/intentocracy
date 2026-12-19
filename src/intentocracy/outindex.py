"""Query-ranked excerpt of an output too big for its budget (idea from mksglu/context-mode: index the output, hand back
the part the question asks for; reimplemented, nothing vendored).

Blind `text[:N]` shows only the front and says nothing about what it cut. Here the output is split into chunks (one per
`diff --git` file, else blank-line blocks, each <= CHUNK bytes), ranked by BM25 against the query in a throwaway FTS5 table,
filled into the budget best-first, shown in original order, and the omitted chunks are named so the reader knows what it
did not see. Pure function: no db, no model."""
import re
import sqlite3

from .memory import fts_query

CHUNK = 4096
FILE_HEAD = re.compile(r"^diff --git a/(\S+)", re.M)


def _chunks(text: str) -> list[tuple[str, str]]:
    parts = re.split(r"(?m)^(?=diff --git )", text) if text.startswith("diff --git") else re.split(r"\n\s*\n", text)
    out = []
    for p in parts:
        m = FILE_HEAD.match(p)
        name = m.group(1) if m else p.strip()[:40].replace("\n", " ")
        for i in range(0, len(p), CHUNK):
            out.append((name, p[i:i + CHUNK]))
    return [c for c in out if c[1].strip()]


def excerpt(text: str, query: str, budget: int) -> str:
    """`text` unchanged when it fits, else the best-matching chunks within `budget` plus a note naming what was left out."""
    if len(text) <= budget:
        return text
    chunks = _chunks(text)
    db = sqlite3.connect(":memory:")
    db.execute("CREATE VIRTUAL TABLE c USING fts5(body, tokenize='porter unicode61')")
    db.executemany("INSERT INTO c(rowid, body) VALUES (?,?)", [(i, c[1] + " " + c[0]) for i, c in enumerate(chunks)])
    q = fts_query(query)
    ranked = [r[0] for r in db.execute("SELECT rowid FROM c WHERE c MATCH ? ORDER BY bm25(c)", [q])] if q else []
    db.close()
    order = ranked + [i for i in range(len(chunks)) if i not in ranked]   # unmatched chunks fill in document order
    keep, used = set(), 0
    for i in order:
        n = len(chunks[i][1])
        if used + n <= budget - 200:   # 200 B reserved for the omission note
            keep.add(i)
            used += n
    shown = "\n".join(chunks[i][1].rstrip("\n") for i in sorted(keep))
    left = sorted({chunks[i][0] for i in range(len(chunks)) if i not in keep})
    return shown + (f"\n[... {len(chunks) - len(keep)} of {len(chunks)} chunks omitted, {len(text) - used} B; not shown: "
                    f"{', '.join(left)[:150]}]" if left else "")
