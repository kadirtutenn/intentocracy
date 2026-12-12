"""Inverted index: term -> {doc_id: term frequency}."""

from collections import Counter, defaultdict

from .text import term, tokens


class Index:
    def __init__(self):
        self._docs = {}
        self._postings = defaultdict(Counter)

    def __len__(self):
        return len(self._docs)

    def __contains__(self, doc_id):
        return doc_id in self._docs

    def add(self, doc_id, text):
        """Index a new document. Raises ValueError if the id is already indexed."""
        if doc_id in self._docs:
            raise ValueError("document %r already indexed" % (doc_id,))
        self._docs[doc_id] = text
        for t in tokens(text):
            self._postings[t][doc_id] += 1

    def remove(self, doc_id):
        """Forget a document. Raises KeyError if it is unknown."""
        text = self._docs.pop(doc_id)
        for t in tokens(text):
            docs = self._postings[t]
            docs[doc_id] -= 1
            if docs[doc_id] <= 0:
                del docs[doc_id]
            if not docs:
                del self._postings[t]

    def update(self, doc_id, text):
        """Replace the text of an indexed document."""
        if doc_id not in self._docs:
            raise KeyError(doc_id)
        self._docs[doc_id] = text
        self.remove(doc_id)
        self.add(doc_id, text)

    def text(self, doc_id):
        return self._docs[doc_id]

    def postings(self, t):
        """{doc_id: frequency} for an already normalised term, in indexing order."""
        return dict(self._postings.get(t, {}))

    def tf(self, t, doc_id):
        return self._postings.get(t, {}).get(doc_id, 0)

    def df(self, t):
        return len(self._postings.get(t, {}))

    def doc_freq(self, word):
        """Number of documents containing `word` (normalised like a query word)."""
        t = term(word)
        return self.df(t) if t is not None else 0

    def vocabulary(self):
        """Sorted list of the terms that occur in at least one document."""
        return sorted(t for t, docs in self._postings.items() if docs)
