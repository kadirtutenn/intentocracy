"""Query parsing and search."""

from .rank import rank
from .text import term


def parse_query(query):
    """Split a query into (required terms, excluded terms).

    Words prefixed with '-' exclude documents. Stopwords are ignored.
    """
    must, excluded = [], []
    for raw in query.split():
        negative = raw.startswith("-") and len(raw) > 1
        t = term(raw[1:] if negative else raw)
        if t is None:
            continue
        (excluded if negative else must).append(t)
    return must, excluded


def search(index, query, limit=None):
    """Ids of documents containing every required term and no excluded term, best first."""
    must, excluded = parse_query(query)
    if not must:
        return []
    first = index.postings(must[0])
    candidates = [d for d in first if all(d in index.postings(t) for t in must[1:])]
    banned = (d for t in excluded for d in index.postings(t))
    hits = [d for d in candidates if d not in banned]
    ranked = rank(index, hits, must)
    return ranked if limit is None else ranked[:limit]


def explain(index, query, doc_id):
    """Per-term (term, tf, df) triples used when scoring `doc_id` for `query`."""
    must, _ = parse_query(query)
    return [(t, index.tf(t, doc_id), index.df(t)) for t in must]
