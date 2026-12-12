# Bug report: `minisearch` returns wrong search results

The repository contains `minisearch`, a small in-memory full-text index (stdlib only).

Public API: `from minisearch import Index, search, parse_query, explain, load_records, normalize, tokens, highlight`.
`Index` methods: `add(doc_id, text)`, `remove(doc_id)`, `update(doc_id, text)`, `text(doc_id)`, `postings(term)`, `tf(term, doc_id)`, `df(term)`, `doc_freq(word)`, `vocabulary()`, `len(index)`, `doc_id in index`.

## Intended behaviour

- Text is split into word tokens (`\w+`); the stopwords in `minisearch.text.STOPWORDS` (for example "the", "and", "of") are ignored in documents and in queries.
- Matching must be insensitive to case using full Unicode case folding (so `"STRASSE"` finds a document containing `"Straße"`) and to Unicode compatibility forms (NFKC): a document written with a decomposed accent (`"café"`) is found by the query `"café"` and the other way round, and full-width `"ＰＹＴＨＯＮ"` is found by `"python"`. `tokens()` returns the normalised terms, e.g. `tokens("Straße")` is `["strasse"]`.
- `search(index, query, limit=None)`: every plain word in the query is required; a word prefixed with `-` excludes every document that contains it. A query with no required words returns `[]`.
- Ranking: score = sum over the required query terms of `tf × idf`, `idf = ln(1 + N / df)`, where N is the number of indexed documents and df the number of documents containing the term. Results are ordered by score (highest first), equal scores by doc id ascending. `limit` truncates the ranked list.
- `df(term)` / `doc_freq(word)` count the documents currently containing the term; `vocabulary()` is the sorted list of terms that occur in at least one indexed document; `explain(index, query, doc_id)` returns `(term, tf, df)` for each required query term.

## What users see

1. A removed document is still returned by `search` (`add("d1", ...)`, `remove("d1")`, the query still lists `"d1"`), and document frequencies and `vocabulary()` still include it.
2. After `update(doc_id, new_text)` the document is still found by words that appeared only in its old text. Bulk loads with `load_records` show the same problem for replaced records.
3. Exclusions are unreliable: with documents `x = "apple pie"` and `y = "apple tart"` (added in that order), `search(idx, "apple -tart")` returns `["x", "y"]` instead of `["x"]`.
4. `"STRASSE"` does not find `"Straße"`, and accented words typed in decomposed form never match their composed form.

## Behaviour that must be preserved

- `add` of an id that is already indexed raises `ValueError`; `remove` and `update` of an unknown id raise `KeyError`. A removed id can be added again.
- Ranking, tie-breaking, stopword handling and `limit` work exactly as described above.
- `highlight(text, query)` wraps each word of `text` that matches a required query term in `[` `]`, keeping the original spelling (`highlight("Apple pie and apple", "apple -pie")` is `"[Apple] pie and [apple]"`); a query without required terms returns the text unchanged.
- `load_records(index, lines)` keeps its format (`id<TAB>text`, `#` comments, a record for an existing id replaces it, an empty text removes it) and keeps returning `(added, updated, removed)`.

Do not rename public functions, methods or parameters, and do not change their order. Keep the package stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
