"""Marking query matches in a document for display."""

import re

from .query import parse_query
from .text import term

_WORD = re.compile(r"\w+")


def highlight(text, query, before="[", after="]"):
    """Wrap every word of `text` that matches a required query term.

    The original spelling of the word is kept; only the markers are added.
    """
    must, _ = parse_query(query)
    wanted = set(must)
    if not wanted:
        return text
    out = []
    pos = 0
    for match in _WORD.finditer(text):
        out.append(text[pos:match.start()])
        word = match.group(0)
        if term(word) in wanted:
            out.append(before + word + after)
        else:
            out.append(word)
        pos = match.end()
    out.append(text[pos:])
    return "".join(out)
