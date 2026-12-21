"""TF-IDF scoring."""

import math


def idf(index, t):
    df = index.df(t)
    if not df:
        return 0.0
    return math.log(1 + len(index) / df)


def score(index, doc_id, terms):
    return sum(index.tf(t, doc_id) * idf(index, t) for t in terms)


def rank(index, doc_ids, terms):
    """Highest score first; equal scores by doc id ascending."""
    return sorted(doc_ids, key=lambda d: (-score(index, d, terms), d))
