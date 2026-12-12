"""Text normalisation and tokenisation shared by indexing and querying."""

import re
import unicodedata

STOPWORDS = frozenset(
    "a an and are as at be by for in is it of on or the to with".split()
)

_WORD = re.compile(r"\w+")


def normalize(text):
    """Bring text to the canonical form used for matching."""
    return unicodedata.normalize("NFKC", text).casefold()


def tokens(text):
    """Split text into normalised terms, dropping stopwords."""
    return [w for w in _WORD.findall(normalize(text)) if w not in STOPWORDS]


def term(word):
    """Normalise a single query word. Returns None if nothing searchable is left."""
    found = tokens(word)
    return found[0] if found else None
